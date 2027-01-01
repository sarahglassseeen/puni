//! A small Bot API client. Errors never contain the bot token.

use crate::util;
use punibot_core::channels::SendError;
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ApiError {
    /// Telegram's `error_code` (or the HTTP status); 0 for network errors.
    pub code: u16,
    pub description: String,
    /// `parameters.retry_after` of a 429.
    pub retry_after: Option<u64>,
    /// Telegram was never reached.
    pub unreached: bool,
}

impl ApiError {
    fn network(e: reqwest::Error) -> Self {
        Self { code: 0, unreached: e.is_connect(), description: e.without_url().to_string(), retry_after: None }
    }
    /// 401/404: the token is wrong or revoked.
    pub fn bad_token(&self) -> bool {
        matches!(self.code, 401 | 404)
    }
    pub fn retryable(&self) -> bool {
        self.code == 0 || self.code == 429 || self.code >= 500
    }
    /// Telegram has got it, and nobody said what became of it: the answer never
    /// came, or only a server in front of it answered.
    pub fn unanswered(&self) -> bool {
        self.lost() || self.code >= 500
    }
    /// It went out, and no answer came at all: the time was over, or the line broke.
    pub fn lost(&self) -> bool {
        self.code == 0 && !self.unreached
    }
    pub fn not_modified(&self) -> bool {
        self.description.to_ascii_lowercase().contains("message is not modified")
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code == 0 { write!(f, "{}", self.description) } else { write!(f, "{} ({})", self.description, self.code) }
    }
}

impl From<ApiError> for SendError {
    fn from(e: ApiError) -> Self {
        // (A text has gone once more by then, `Telegram::send_text`.)
        if e.lost() {
            return util::unknown("Telegram");
        }
        SendError { message: format!("Telegram: {e}"), retryable: e.retryable(), retry_after: e.retry_after.map(Duration::from_secs) }
    }
}

#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Api {
    pub fn new(http: reqwest::Client, base: &str, token: &str) -> Self {
        Self { http, base: base.trim_end_matches('/').to_string(), token: token.to_string() }
    }

    /// Download URL for a `file_path` returned by `getFile`.
    pub fn file_url(&self, path: &str) -> String {
        format!("{}/file/bot{}/{}", self.base, self.token, path.trim_start_matches('/'))
    }

    /// Remove the token from a message (download errors may quote the URL).
    pub fn scrub(&self, msg: &str) -> String {
        if self.token.is_empty() { msg.to_string() } else { msg.replace(&self.token, "<token>") }
    }

    pub async fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<Value, ApiError> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let resp = self.http.post(url).json(body).timeout(timeout).send().await;
        Self::parse(resp).await
    }

    pub async fn call_multipart(&self, method: &str, form: reqwest::multipart::Form, timeout: Duration) -> Result<Value, ApiError> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let resp = self.http.post(url).multipart(form).timeout(timeout).send().await;
        Self::parse(resp).await
    }

    async fn parse(resp: reqwest::Result<reqwest::Response>) -> Result<Value, ApiError> {
        let resp = resp.map_err(ApiError::network)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(ApiError::network)?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
        let code = v.get("error_code").and_then(Value::as_u64).map(|c| c as u16).unwrap_or(if status == 200 { 502 } else { status });
        let description = v
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}"));
        let retry_after = v.pointer("/parameters/retry_after").and_then(Value::as_u64);
        Err(ApiError { code, description, retry_after, unreached: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether something can have arrived decides if a file is sent once more.
    #[tokio::test]
    async fn knows_whether_telegram_was_reached() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let api = Api::new(reqwest::Client::builder().no_proxy().build().unwrap(), &base, "1:x");
        let body = Value::Null;
        let call = || api.call("sendMessage", &body, Duration::from_secs(10));
        // Somebody is there, and hangs up without a word.
        let (sent, ()) = tokio::join!(call(), async { drop(listener.accept().await) });
        let e = sent.unwrap_err();
        assert!(e.code == 0 && !e.unreached && e.unanswered(), "{e:?}");
        // Nobody is there any more.
        drop(listener);
        let e = call().await.unwrap_err();
        assert!(e.code == 0 && e.unreached && !e.unanswered(), "{e:?}");

        for (code, unanswered) in [(413, false), (429, false), (500, true), (502, true), (504, true)] {
            assert_eq!(ApiError { code, unreached: false, ..e.clone() }.unanswered(), unanswered, "{code}");
        }
        // What may be there is not for the manager to send again. The rest is.
        assert!(SendError::from(e.clone()).retryable && SendError::from(ApiError { code: 502, unreached: false, ..e.clone() }).retryable);
        assert!(SendError::from(ApiError { unreached: false, ..e }).may_be_there());
    }
}
