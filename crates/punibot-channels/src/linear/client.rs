//! Linear API client: OAuth token exchange and refresh, GraphQL with the
//! workspace's app token, Agent Activities, file upload/download.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::state::{now, Installation, Store};
use super::Cfg;
use crate::util;

pub const SCOPES: &[&str] = &["read", "write", "app:mentionable", "app:assignable"];
pub const MAX_DOWNLOAD_BYTES: usize = 40 * 1024 * 1024;
const MAX_UPLOAD_BYTES: u64 = 40 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub message: String,
    pub retryable: bool,
    pub retry_after: Option<f64>,
}

impl ApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: false, retry_after: None }
    }
    fn retry(message: impl Into<String>) -> Self {
        Self { message: message.into(), retryable: true, retry_after: None }
    }
    fn status(status: u16, message: impl Into<String>, headers: &reqwest::header::HeaderMap) -> Self {
        let retryable = status == 429 || status >= 500;
        Self { message: message.into(), retryable, retry_after: if retryable { retry_after(headers) } else { None } }
    }
    fn is_auth(&self) -> bool {
        self.message.to_lowercase().contains("authentication")
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::retry(format!("Linear request failed: {}", e.without_url()))
    }
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<f64> {
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<f64>().ok());
    if let Some(v) = get("retry-after").filter(|v| *v >= 0.0) {
        return Some(v);
    }
    ["x-ratelimit-endpoint-requests-reset", "x-ratelimit-requests-reset", "x-ratelimit-complexity-reset"].iter().find_map(|k| {
        get(k).map(|reset| ((if reset > 10_000_000_000.0 { reset / 1000.0 } else { reset }) - now()).max(0.0))
    })
}

fn req_obj<'a>(v: &'a Value, key: &str) -> Result<&'a Value, ApiError> {
    v.get(key).filter(|x| x.is_object()).ok_or_else(|| ApiError::new(format!("Linear response is missing {key}")))
}

fn req_str(v: &Value, key: &str) -> Result<String, ApiError> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string).ok_or_else(|| ApiError::new(format!("Linear response is missing {key}")))
}

fn scopes(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => s.replace(',', " ").split_whitespace().map(str::to_string).collect(),
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        _ => Vec::new(),
    }
}

fn expires_in(v: &Value) -> f64 {
    v.get("expires_in").and_then(Value::as_f64).map(|e| e.max(60.0)).unwrap_or(86400.0)
}

fn missing_scopes(have: &[String]) -> Vec<&'static str> {
    SCOPES.iter().copied().filter(|s| !have.iter().any(|h| h == s)).collect()
}

pub struct Client {
    pub http: reqwest::Client,
    pub cfg: Cfg,
    pub store: Store,
    refresh: tokio::sync::Mutex<()>,
}

impl Client {
    pub fn new(http: reqwest::Client, cfg: Cfg, store: Store) -> Self {
        Self { http, cfg, store, refresh: Default::default() }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.api_base.trim_end_matches('/'))
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<Value, ApiError> {
        let resp = self.http.post(self.url("/oauth/token")).form(form).timeout(Duration::from_secs(30)).send().await?;
        let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
        let body: Value = resp.json().await.map_err(|_| ApiError::status(status, "Linear returned a non-JSON response", &headers))?;
        if status >= 400 {
            let detail = body.get("error_description").or_else(|| body.get("error")).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| status.to_string());
            return Err(ApiError::status(status, format!("Linear OAuth request failed: {detail}"), &headers));
        }
        Ok(body)
    }

    /// Finish the OAuth install: exchange the code, read who we are, save.
    pub async fn exchange_code(&self, code: &str, verifier: &str) -> Result<Installation, ApiError> {
        let redirect = self.cfg.redirect_uri();
        let token = self
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &redirect),
                ("client_id", &self.cfg.client_id),
                ("client_secret", &self.cfg.client_secret),
                ("code_verifier", verifier),
            ])
            .await?;
        let access = req_str(&token, "access_token")?;
        let identity = self.graphql_with_token(&access, "query PunibotLinearIdentity { viewer { id organization { id name } } }", json!({})).await?;
        let viewer = req_obj(&identity, "viewer")?;
        let org = req_obj(viewer, "organization")?;
        let scope = scopes(token.get("scope"));
        let missing = missing_scopes(&scope);
        if !missing.is_empty() {
            return Err(ApiError::new(format!("Linear authorization is missing required scope(s): {}", missing.join(", "))));
        }
        let inst = Installation {
            organization_id: req_str(org, "id")?,
            oauth_client_id: self.cfg.client_id.clone(),
            organization_name: org.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            app_user_id: req_str(viewer, "id")?,
            access_token: access,
            refresh_token: req_str(&token, "refresh_token")?,
            expires_at: now() + expires_in(&token),
            scope,
            authorized_at: 0.0,
        };
        self.store.save_installation(inst.clone(), true).map_err(ApiError::new)?;
        Ok(self.store.installation(&inst.organization_id).unwrap_or(inst))
    }

    async fn fresh_installation(&self, org: &str) -> Result<Installation, ApiError> {
        let inst = self.store.installation(org).ok_or_else(|| ApiError::new(format!("No Linear OAuth installation for organization {org}")))?;
        if inst.oauth_client_id != self.cfg.client_id {
            return Err(ApiError::new("The Linear workspace was authorized for a different OAuth Client ID; reconnect it"));
        }
        if inst.expires_at <= now() + 60.0 {
            return self.refresh(org, false).await;
        }
        Ok(inst)
    }

    async fn refresh(&self, org: &str, force: bool) -> Result<Installation, ApiError> {
        let _g = self.refresh.lock().await;
        let inst = self.store.installation(org).ok_or_else(|| ApiError::new(format!("No Linear OAuth installation for organization {org}")))?;
        if inst.oauth_client_id != self.cfg.client_id {
            return Err(ApiError::new("Linear authorization changed; reconnect the workspace"));
        }
        if !force && inst.expires_at > now() + 60.0 {
            return Ok(inst);
        }
        let token = self
            .token_request(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &inst.refresh_token),
                ("client_id", &self.cfg.client_id),
                ("client_secret", &self.cfg.client_secret),
            ])
            .await?;
        let mut new = inst.clone();
        new.access_token = req_str(&token, "access_token")?;
        new.refresh_token = req_str(&token, "refresh_token")?;
        new.expires_at = now() + expires_in(&token);
        let scope = scopes(token.get("scope"));
        if !scope.is_empty() {
            new.scope = scope;
        }
        let missing = missing_scopes(&new.scope);
        if !missing.is_empty() {
            return Err(ApiError::new(format!("Refreshed Linear authorization is missing required scope(s): {}", missing.join(", "))));
        }
        if !self.store.refresh_installation(&inst, &new).map_err(ApiError::new)? {
            return Err(ApiError::retry("Linear authorization changed during token refresh; retry the request"));
        }
        Ok(new)
    }

    pub async fn graphql_with_token(&self, token: &str, query: &str, variables: Value) -> Result<Value, ApiError> {
        let resp = self
            .http
            .post(self.url("/graphql"))
            .bearer_auth(token)
            .json(&json!({ "query": query, "variables": variables }))
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
        if status == 401 || status == 403 {
            return Err(ApiError::new("Linear authentication failed"));
        }
        let body: Value = resp.json().await.map_err(|_| ApiError::status(status, "Linear returned a non-JSON response", &headers))?;
        if let Some(errors) = body.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
            let mut retryable = false;
            let msgs: Vec<String> = errors
                .iter()
                .map(|e| {
                    let m = e.get("message").and_then(Value::as_str).unwrap_or("GraphQL error").to_string();
                    let code = e.pointer("/extensions/code").and_then(Value::as_str).unwrap_or("").to_uppercase();
                    retryable |= matches!(code.as_str(), "INTERNAL_ERROR" | "INTERNAL_SERVER_ERROR" | "RATELIMITED" | "SERVICE_UNAVAILABLE")
                        || m.to_lowercase().contains("internal");
                    m
                })
                .collect();
            return Err(ApiError { message: msgs.join("; "), retryable, retry_after: if retryable { retry_after(&headers) } else { None } });
        }
        if status >= 400 {
            return Err(ApiError::status(status, format!("Linear API request failed with HTTP {status}"), &headers));
        }
        body.get("data").filter(|d| d.is_object()).cloned().ok_or_else(|| ApiError::new("Linear API response did not contain data"))
    }

    /// GraphQL as the app in a workspace (refreshing the token when needed).
    pub async fn graphql(&self, org: &str, query: &str, variables: Value) -> Result<Value, ApiError> {
        let inst = self.fresh_installation(org).await?;
        match self.graphql_with_token(&inst.access_token, query, variables.clone()).await {
            Err(e) if e.is_auth() => {}
            r => return r,
        }
        let inst = self.refresh(org, true).await?;
        self.graphql_with_token(&inst.access_token, query, variables).await
    }

    async fn connection_nodes(&self, org: &str, query: &str, vars: Value, path: &[&str]) -> Result<Vec<Value>, ApiError> {
        let mut nodes = Vec::new();
        let mut cursor = Value::Null;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let mut v = vars.clone();
            v["after"] = cursor.clone();
            let mut conn = self.graphql(org, query, v).await?;
            for k in path {
                conn = req_obj(&conn, k)?.clone();
            }
            let raw = conn.get("nodes").and_then(Value::as_array).ok_or_else(|| ApiError::new("Linear returned an invalid member directory"))?;
            nodes.extend(raw.iter().cloned());
            let page = req_obj(&conn, "pageInfo")?;
            match page.get("hasNextPage").and_then(Value::as_bool) {
                Some(false) => return Ok(nodes),
                Some(true) => {}
                None => return Err(ApiError::new("Linear returned incomplete pagination information")),
            }
            let c = req_str(page, "endCursor")?;
            if !seen.insert(c.clone()) {
                return Err(ApiError::new("Linear returned a repeated member directory cursor"));
            }
            cursor = json!(c);
        }
        Err(ApiError::new("Linear member directory is too large"))
    }

    /// Active humans in teams visible to the app (filtered to one user when
    /// given): used to admit a request, so departed members stop working.
    pub async fn list_members(&self, org: &str, user_id: Option<&str>) -> Result<Vec<Value>, ApiError> {
        let teams = self
            .connection_nodes(org, "query PunibotMemberTeams($after: String) { teams(first: 50, after: $after) { nodes { id name } pageInfo { hasNextPage endCursor } } }", json!({}), &["teams"])
            .await?;
        let mut members: Vec<Value> = Vec::new();
        for team in teams {
            let team_id = req_str(&team, "id")?;
            let filter = user_id.map(|u| json!({ "id": { "eq": u } })).unwrap_or(Value::Null);
            let nodes = self
                .connection_nodes(
                    org,
                    "query PunibotTeamMembers($team: String!, $after: String, $filter: UserFilter) { team(id: $team) { members(first: 50, after: $after, filter: $filter) { nodes { id name active app } pageInfo { hasNextPage endCursor } } } }",
                    json!({ "team": team_id, "filter": filter }),
                    &["team", "members"],
                )
                .await?;
            for n in nodes {
                let (Some(active), Some(app)) = (n.get("active").and_then(Value::as_bool), n.get("app").and_then(Value::as_bool)) else {
                    return Err(ApiError::new("Linear returned an incomplete member identity"));
                };
                if !active || app {
                    continue;
                }
                let id = req_str(&n, "id")?;
                if user_id.is_some_and(|u| u != id) {
                    return Err(ApiError::new("Linear returned an unexpected member identity"));
                }
                if !members.iter().any(|m| m["id"] == id.as_str()) {
                    members.push(json!({ "id": id, "name": n.get("name").cloned().unwrap_or(Value::Null) }));
                }
            }
        }
        Ok(members)
    }

    pub async fn create_activity(&self, org: &str, session: &str, content: Value, ephemeral: bool, signal: Option<&str>, signal_metadata: Option<Value>) -> Result<(), ApiError> {
        let mut input = json!({ "id": uuid::Uuid::new_v4().to_string(), "agentSessionId": session, "content": content, "ephemeral": ephemeral });
        if let Some(s) = signal {
            input["signal"] = json!(s);
        }
        if let Some(m) = signal_metadata {
            input["signalMetadata"] = m;
        }
        let data = self
            .graphql(
                org,
                "mutation PunibotAgentActivityCreate($input: AgentActivityCreateInput!) { agentActivityCreate(input: $input) { success agentActivity { id } } }",
                json!({ "input": input }),
            )
            .await?;
        if req_obj(&data, "agentActivityCreate")?.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(ApiError::new("Linear did not accept the agent activity"));
        }
        Ok(())
    }

    /// Upload a local file; returns its Linear asset URL.
    pub async fn upload_file(&self, org: &str, path: &Path) -> Result<String, ApiError> {
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let meta = std::fs::metadata(path).map_err(|e| ApiError::new(format!("Unable to read attachment {name}: {e}")))?;
        if !meta.is_file() {
            return Err(ApiError::new(format!("Attachment is not a file: {name}")));
        }
        if meta.len() > MAX_UPLOAD_BYTES {
            return Err(ApiError::new(format!("Attachment {name} is larger than the 40 MB Linear upload limit")));
        }
        let ctype = util::mime_for(path);
        let data = self
            .graphql(
                org,
                "mutation PunibotFileUpload($filename: String!, $contentType: String!, $size: Int!) { fileUpload(filename: $filename, contentType: $contentType, size: $size) { success uploadFile { uploadUrl assetUrl headers { key value } } } }",
                json!({ "filename": name, "contentType": ctype, "size": meta.len() }),
            )
            .await?;
        let result = req_obj(&data, "fileUpload")?;
        if result.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(ApiError::new("Linear did not create an attachment upload"));
        }
        let upload = req_obj(result, "uploadFile")?;
        let (upload_url, asset_url) = (req_str(upload, "uploadUrl")?, req_str(upload, "assetUrl")?);
        punibot_core::tools::web::resolve_url_target(&upload_url, false, &[]).await.map_err(|e| ApiError::new(format!("Linear returned an unsafe upload URL: {e}")))?;
        let mut req = self.http.put(&upload_url).timeout(Duration::from_secs(300));
        let mut has = (false, false);
        for h in upload.get("headers").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(k), Some(v)) = (h.get("key").and_then(Value::as_str), h.get("value").and_then(Value::as_str)) {
                has.0 |= k.eq_ignore_ascii_case("content-type");
                has.1 |= k.eq_ignore_ascii_case("cache-control");
                req = req.header(k, v);
            }
        }
        if !has.0 {
            req = req.header("Content-Type", ctype);
        }
        if !has.1 {
            req = req.header("Cache-Control", "public, max-age=31536000");
        }
        let bytes = tokio::fs::read(path).await.map_err(|e| ApiError::new(format!("Unable to read attachment {name}: {e}")))?;
        let resp = req.body(bytes).send().await?;
        let status = resp.status().as_u16();
        if status >= 400 {
            return Err(ApiError::status(status, format!("Linear attachment upload failed with HTTP {status}"), resp.headers()));
        }
        Ok(asset_url)
    }

    /// Download a private `https://uploads.linear.app/…` file (bounded).
    pub async fn download_file(&self, org: &str, url: &str, max_bytes: usize) -> Result<(Vec<u8>, String), ApiError> {
        let ok = reqwest::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.host_str() == Some("uploads.linear.app"));
        if !ok {
            return Err(ApiError::new("Linear attachment URL must use https://uploads.linear.app"));
        }
        let inst = self.fresh_installation(org).await?;
        match self.download_with_token(url, &inst.access_token, max_bytes).await {
            Err(e) if e.is_auth() => {}
            r => return r,
        }
        let inst = self.refresh(org, true).await?;
        self.download_with_token(url, &inst.access_token, max_bytes).await
    }

    async fn download_with_token(&self, url: &str, token: &str, max_bytes: usize) -> Result<(Vec<u8>, String), ApiError> {
        use futures_util::StreamExt;
        let resp = self.http.get(url).bearer_auth(token).timeout(Duration::from_secs(120)).send().await?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(ApiError::new("Linear attachment authentication failed"));
        }
        if status >= 400 {
            return Err(ApiError::status(status, format!("Linear attachment download failed with HTTP {status}"), resp.headers()));
        }
        if resp.content_length().is_some_and(|n| n as usize > max_bytes) {
            return Err(ApiError::new("Linear attachment exceeds the download budget"));
        }
        let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").split(';').next().unwrap_or("").trim().to_string();
        let mut data = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            data.extend_from_slice(&chunk?);
            if data.len() > max_bytes {
                return Err(ApiError::new("Linear attachment exceeds the download budget"));
            }
        }
        Ok((data, ctype))
    }
}
