//! AWS Bedrock Converse (streaming), signed with SigV4 or a Bedrock API key.
//! Port of `nanobot/providers/bedrock_provider.py` without boto3.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use tokio::sync::mpsc;

use crate::config::ResolvedModelRuntime;
use crate::providers::{claude_thinking, convert_messages_to_anthropic, headers_timeout, send, silent_for, stopped, stream_idle_timeout, ErrorKind, LlmResponse, ProviderError, StreamChunk, ToolCall};

pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

/// Reads `[section]` key/values from an AWS ini file.
fn ini_section(path: &std::path::Path, section: &str) -> HashMap<String, String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = HashMap::new();
    let mut cur = String::new();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') && l.ends_with(']') {
            cur = l[1..l.len() - 1].trim().to_string();
        } else if cur == section {
            if let Some((k, v)) = l.split_once('=') {
                out.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    out
}

fn aws_dir() -> std::path::PathBuf {
    dirs::home_dir().unwrap_or_default().join(".aws")
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

pub fn region(runtime: &ResolvedModelRuntime) -> String {
    if let Some(r) = runtime.region.clone().filter(|r| !r.trim().is_empty()) {
        return r;
    }
    if let Some(r) = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")) {
        return r;
    }
    let profile = runtime.profile.clone().or_else(|| env("AWS_PROFILE")).unwrap_or_else(|| "default".into());
    let section = if profile == "default" { profile } else { format!("profile {profile}") };
    ini_section(&aws_dir().join("config"), &section).remove("region").unwrap_or_else(|| "us-east-1".into())
}

/// The keys to sign with. `named` is the profile from Settings.
pub fn credentials(named: Option<&str>) -> Option<Credentials> {
    find_credentials(named, &aws_dir().join("credentials"), env)
}

/// A profile that was named goes before the keys of the environment, as with
/// AWS's own tools: those may belong to another account, and that one would pay.
fn find_credentials(named: Option<&str>, file: &std::path::Path, env: impl Fn(&str) -> Option<String>) -> Option<Credentials> {
    if let (None, Some(a), Some(s)) = (named, env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Some(Credentials { access_key: a, secret_key: s, session_token: env("AWS_SESSION_TOKEN") });
    }
    let profile = named.map(ToString::to_string).or_else(|| env("AWS_PROFILE")).unwrap_or_else(|| "default".into());
    let mut sec = ini_section(file, &profile);
    Some(Credentials {
        access_key: sec.remove("aws_access_key_id")?,
        secret_key: sec.remove("aws_secret_access_key")?,
        session_token: sec.remove("aws_session_token"),
    })
}

fn sha256_hex(data: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&k, data).as_ref().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// RFC 3986 encoding as SigV4 wants it (each path segment encoded).
fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || "-_.~".contains(c) || (keep_slash && c == '/') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// SigV4 headers (`authorization`, `x-amz-date`, …) for one request; `path` as
/// it is sent.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &str,
    host: &str,
    path: &str,
    query: &BTreeMap<String, String>,
    body: &[u8],
    region: &str,
    service: &str,
    creds: &Credentials,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let payload_hash = sha256_hex(body);
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    headers.insert("host".into(), host.to_string());
    headers.insert("x-amz-date".into(), amz_date.clone());
    headers.insert("x-amz-content-sha256".into(), payload_hash.clone());
    if let Some(t) = &creds.session_token {
        headers.insert("x-amz-security-token".into(), t.clone());
    }
    let canonical_query = query.iter().map(|(k, v)| format!("{}={}", uri_encode(k, false), uri_encode(v, false))).collect::<Vec<_>>().join("&");
    // All services but S3 want each segment encoded once more than it is sent.
    let canonical_path = uri_encode(path, true);
    let signed_headers = headers.keys().cloned().collect::<Vec<_>>().join(";");
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
    let canonical = format!("{method}\n{canonical_path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical.as_bytes()));
    let k_date = hmac(format!("AWS4{}", creds.secret_key).as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex(&hmac(&k_signing, to_sign.as_bytes()));
    let mut out: Vec<(String, String)> = headers.into_iter().filter(|(k, _)| k != "host").collect();
    out.push((
        "authorization".into(),
        format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}", creds.access_key),
    ));
    out
}

/// Anthropic-shaped blocks -> Converse blocks.
fn converse_block(b: &Value) -> Option<Value> {
    match b.get("type").and_then(Value::as_str)? {
        "text" => Some(json!({ "text": b.get("text").and_then(Value::as_str).unwrap_or("") })),
        "image" => {
            let src = b.get("source")?;
            let data = src.get("data").and_then(Value::as_str)?;
            let mime = src.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
            let format = mime.rsplit('/').next().unwrap_or("png").replace("jpg", "jpeg");
            Some(json!({ "image": { "format": format, "source": { "bytes": data } } }))
        }
        "tool_use" => Some(json!({ "toolUse": { "toolUseId": b["id"], "name": b["name"], "input": b["input"] } })),
        "tool_result" => {
            let content = match b.get("content") {
                Some(Value::Array(a)) => a.iter().filter_map(converse_block).collect::<Vec<_>>(),
                Some(v) => vec![json!({ "text": v.as_str().map(ToString::to_string).unwrap_or_else(|| v.to_string()) })],
                None => vec![json!({ "text": "" })],
            };
            Some(json!({ "toolResult": { "toolUseId": b["tool_use_id"], "content": content } }))
        }
        "thinking" => Some(json!({ "reasoningContent": { "reasoningText": { "text": b["thinking"], "signature": b["signature"] } } })),
        "redacted_thinking" => Some(json!({ "reasoningContent": { "redactedContent": b["data"] } })),
        _ => None,
    }
}

/// The name the rules for Claude and the table of limits go by. An ARN ends in the
/// model's own name, but that of an application inference profile (or of throughput
/// that was bought) in an id: then the preset's name says it, if the owner has called it
/// "Claude Sonnet 4.5", say.
pub(crate) fn known_as(rt: &ResolvedModelRuntime) -> std::borrow::Cow<'_, str> {
    let id = rt.backend == "bedrock" && rt.model.contains("arn:") && rt.model.rsplit('/').next().is_some_and(|last| !last.contains('.'));
    let preset = rt.preset_name.trim().to_lowercase();
    if id && preset.contains("claude") && !rt.model.contains("claude") { preset.replace([' ', '_'], "-").into() } else { rt.model.as_str().into() }
}

pub fn build_body(runtime: &ResolvedModelRuntime, system_prompt: &str, messages: &[Value], tools: &[Value]) -> Value {
    let msgs: Vec<Value> = convert_messages_to_anthropic(messages)
        .into_iter()
        .map(|m| {
            let content: Vec<Value> = match &m["content"] {
                Value::String(s) => vec![json!({ "text": s })],
                Value::Array(a) => a.iter().filter_map(converse_block).collect(),
                _ => vec![],
            };
            json!({ "role": m["role"], "content": content })
        })
        .collect();
    let mut max_tokens = if runtime.max_tokens > 0 { runtime.max_tokens } else { 8_192 };
    let mut body = json!({ "messages": msgs });
    if !system_prompt.trim().is_empty() {
        body["system"] = json!([{ "text": system_prompt }]);
    }
    let mut fields = json!({});
    let mut sampling = true;
    let name = known_as(runtime);
    if name.contains("claude") {
        let effort = runtime.reasoning_effort.as_deref().map(str::to_lowercase);
        let (thinking, level) = claude_thinking(&name, effort.as_deref(), &crate::model_limits::refused(runtime), max_tokens);
        let budget = thinking.as_ref().and_then(|t| t.get("budget_tokens")).and_then(Value::as_u64).unwrap_or(0) as u32;
        if budget > 0 {
            max_tokens = max_tokens.max(budget + 4_096);
        }
        sampling = thinking.is_none() && !crate::providers::no_sampling(&name);
        if let Some(t) = thinking {
            fields["thinking"] = t;
        }
        if let Some(l) = level {
            fields["output_config"] = json!({ "effort": l });
        }
    }
    body["inferenceConfig"] = json!({ "maxTokens": max_tokens });
    if sampling {
        body["inferenceConfig"]["temperature"] = json!(runtime.temperature);
    }
    if fields.as_object().is_some_and(|o| !o.is_empty()) {
        body["additionalModelRequestFields"] = fields;
    }
    let specs: Vec<Value> = tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            Some(json!({ "toolSpec": {
                "name": f.get("name")?,
                "description": f.get("description").cloned().unwrap_or(json!("")),
                "inputSchema": { "json": f.get("parameters").cloned().unwrap_or(json!({ "type": "object" })) },
            } }))
        })
        .collect();
    if !specs.is_empty() {
        body["toolConfig"] = json!({ "tools": specs });
    }
    if let Some(extra) = runtime.extra_body.clone().filter(Value::is_object) {
        crate::config::deep_merge(&mut body, extra);
    }
    body
}

/// One decoded `application/vnd.amazon.eventstream` frame.
pub struct Frame {
    pub headers: HashMap<String, String>,
    pub payload: Vec<u8>,
}

/// Pops one complete frame from the front of `buf`.
pub fn decode_frame(buf: &mut Vec<u8>) -> Result<Option<Frame>, String> {
    if buf.len() < 12 {
        return Ok(None);
    }
    let total = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let hlen = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    if total < 16 || hlen + 16 > total {
        return Err("Malformed event stream frame".into());
    }
    if buf.len() < total {
        return Ok(None);
    }
    let frame: Vec<u8> = buf.drain(..total).collect();
    let mut headers = HashMap::new();
    let mut i = 12;
    let end = 12 + hlen;
    while i < end {
        let nlen = frame[i] as usize;
        let name = String::from_utf8_lossy(&frame[i + 1..i + 1 + nlen]).to_string();
        i += 1 + nlen;
        let ty = frame[i];
        i += 1;
        let size = match ty {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let l = u16::from_be_bytes([frame[i], frame[i + 1]]) as usize;
                i += 2;
                if ty == 7 {
                    headers.insert(name.clone(), String::from_utf8_lossy(&frame[i..i + l]).to_string());
                }
                l
            }
            _ => return Err("Unknown event stream header type".into()),
        };
        i += size;
    }
    Ok(Some(Frame { headers, payload: frame[end..total - 4].to_vec() }))
}

/// Where a request for `model` goes. An ARN has a slash in it, sent as `%2F`.
fn converse_url(base: &str, model: &str) -> String {
    format!("{base}/model/{}/converse-stream", urlencoding::encode(model))
}

/// Host and path of an address, as they are sent.
fn host_and_path(url: &str) -> (&str, &str) {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split_at(rest.find('/').unwrap_or(rest.len()))
}

pub async fn stream(
    http: &reqwest::Client,
    runtime: &ResolvedModelRuntime,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<LlmResponse, ProviderError> {
    let region = region(runtime);
    let model = runtime.model.strip_prefix("bedrock/").unwrap_or(&runtime.model);
    let host = format!("bedrock-runtime.{region}.amazonaws.com");
    let base = if runtime.api_base.contains("amazonaws.com") || runtime.api_base.starts_with("http://") {
        runtime.api_base.trim_end_matches('/').to_string()
    } else {
        format!("https://{host}")
    };
    let url = converse_url(&base, model);
    let body = serde_json::to_vec(&build_body(runtime, system_prompt, messages, tools)).unwrap_or_default();

    let mut req = http.post(&url).header("content-type", "application/json").header("accept", "application/vnd.amazon.eventstream");
    if !runtime.api_key.is_empty() {
        req = req.bearer_auth(&runtime.api_key);
    } else {
        let named = runtime.profile.as_deref().map(str::trim).filter(|p| !p.is_empty());
        let creds = credentials(named).ok_or_else(|| {
            let why = match named {
                Some(name) => say!(
                    "The AWS profile \"{name}\" has no access key in ~/.aws/credentials. Enter another one in Settings → Providers → AWS Bedrock, or leave the field empty to use the keys of this computer's environment.",
                    "Hồ sơ AWS \"{name}\" không có khóa truy cập trong ~/.aws/credentials. Hãy nhập hồ sơ khác trong Cài đặt → Nhà cung cấp → AWS Bedrock, hoặc để trống ô đó để dùng khóa trong biến môi trường của máy."
                ),
                None => "No AWS credentials: set a Bedrock API key, AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, or ~/.aws/credentials.".into(),
            };
            ProviderError::new(ErrorKind::NoApiKey, why)
        })?;
        let (sign_host, path) = host_and_path(&url);
        for (k, v) in sign("POST", sign_host, path, &BTreeMap::new(), &body, &region, "bedrock", &creds, chrono::Utc::now()) {
            req = req.header(k, v);
        }
    }
    for (k, v) in &runtime.extra_headers {
        req = req.header(k, v);
    }
    let idle = stream_idle_timeout(runtime);
    let resp = send(req.body(body), headers_timeout(runtime), &chunk_tx, cancel_rx).await?;

    use futures_util::StreamExt;
    let mut out = LlmResponse::default();
    let mut calls: BTreeMap<u64, ToolCall> = BTreeMap::new();
    let mut thinking: BTreeMap<u64, Value> = BTreeMap::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            c = tokio::time::timeout(idle, stream.next()) => c.map_err(|_| silent_for(idle))?,
            _ = stopped(cancel_rx) => return Err(ProviderError::cancelled()),
        };
        let Some(item) = next else { break };
        buf.extend_from_slice(&item.map_err(|e| ProviderError::new(ErrorKind::Network, format!("Stream read error: {e}")))?);
        while let Some(frame) = decode_frame(&mut buf).map_err(|e| ProviderError::new(ErrorKind::Server, e))? {
            let ev: Value = serde_json::from_slice(&frame.payload).unwrap_or(Value::Null);
            if frame.headers.get(":message-type").map(String::as_str) == Some("exception") {
                let name = frame.headers.get(":exception-type").cloned().unwrap_or_default();
                let said = ev.get("message").and_then(Value::as_str).unwrap_or("");
                let mut e = ProviderError::in_stream(&format!("{name}: {said}"));
                if name.contains("Throttling") || name.contains("ServiceUnavailable") {
                    e.kind = ErrorKind::RateLimited;
                }
                return Err(e);
            }
            let idx = ev.get("contentBlockIndex").and_then(Value::as_u64).unwrap_or(0);
            match frame.headers.get(":event-type").map(String::as_str).unwrap_or("") {
                "contentBlockStart" => {
                    if let Some(tu) = ev.pointer("/start/toolUse") {
                        calls.insert(idx, ToolCall {
                            id: tu.get("toolUseId").and_then(Value::as_str).unwrap_or("call_0").into(),
                            name: tu.get("name").and_then(Value::as_str).unwrap_or("").into(),
                            arguments: String::new(),
                            extra: None,
                        });
                    }
                }
                "contentBlockDelta" => {
                    let d = ev.get("delta").cloned().unwrap_or(Value::Null);
                    if let Some(t) = d.get("text").and_then(Value::as_str) {
                        out.content.push_str(t);
                        let _ = chunk_tx.send(StreamChunk::TextDelta(t.into()));
                    }
                    if let (Some(tc), Some(p)) = (calls.get_mut(&idx), d.pointer("/toolUse/input").and_then(Value::as_str)) {
                        tc.arguments.push_str(p);
                    }
                    if let Some(r) = d.get("reasoningContent") {
                        let tb = thinking.entry(idx).or_insert_with(|| json!({ "type": "thinking", "thinking": "", "signature": "" }));
                        if let Some(t) = r.get("text").and_then(Value::as_str) {
                            out.reasoning.push_str(t);
                            let _ = chunk_tx.send(StreamChunk::ReasoningDelta(t.into()));
                            tb["thinking"] = json!(format!("{}{t}", tb["thinking"].as_str().unwrap_or("")));
                        }
                        if let Some(s) = r.get("signature").and_then(Value::as_str) {
                            tb["signature"] = json!(format!("{}{s}", tb["signature"].as_str().unwrap_or("")));
                        }
                        if let Some(rc) = r.get("redactedContent") {
                            *tb = json!({ "type": "redacted_thinking", "data": rc });
                        }
                    }
                }
                "messageStop" => {
                    let sr = ev.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
                    out.finish_reason = match sr {
                        "max_tokens" => "length",
                        "tool_use" => "tool_calls",
                        _ => "stop",
                    }
                    .into();
                }
                "metadata" => {
                    if let Some(u) = ev.get("usage") {
                        let g = |k: &str| u.get(k).and_then(Value::as_i64).unwrap_or(0);
                        out.usage.cache_read_tokens = g("cacheReadInputTokens");
                        out.usage.cache_write_tokens = g("cacheWriteInputTokens");
                        out.usage.prompt_tokens = g("inputTokens") + out.usage.cache_read_tokens + out.usage.cache_write_tokens;
                        out.usage.completion_tokens = g("outputTokens");
                    }
                }
                _ => {}
            }
        }
    }
    out.tool_calls = calls.into_values().map(|mut c| {
        if c.arguments.trim().is_empty() {
            c.arguments = "{}".into();
        }
        c
    }).collect();
    if !thinking.is_empty() {
        out.replay = Some(json!({ "thinking_blocks": thinking.into_values().collect::<Vec<_>>() }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigv4_matches_aws_reference_vector() {
        // AWS "get-vanilla" style vector computed with the documented example keys.
        let creds = Credentials {
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let now = chrono::DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z").unwrap().with_timezone(&chrono::Utc);
        let h = sign("GET", "example.amazonaws.com", "/", &BTreeMap::new(), b"", "us-east-1", "service", &creds, now);
        let auth = h.iter().find(|(k, _)| k == "authorization").unwrap().1.clone();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="));
        // Signing key derivation from the AWS docs example.
        let k = hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20150830");
        let k = hmac(&hmac(&hmac(&k, b"us-east-1"), b"iam"), b"aws4_request");
        assert_eq!(hex(&k), "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9");
    }

    /// What AWS works out from a request as it arrived (computed apart, by the
    /// rules of botocore's signer).
    #[test]
    fn the_path_is_signed_as_it_is_sent() {
        let creds = Credentials { access_key: "AKIDEXAMPLE".into(), secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(), session_token: None };
        let now = chrono::DateTime::parse_from_rfc3339("2015-08-30T12:36:00Z").unwrap().with_timezone(&chrono::Utc);
        for (model, sent, signature) in [
            // As it was before ARNs worked.
            ("anthropic.claude-sonnet-4-5-20250929-v1:0", "anthropic.claude-sonnet-4-5-20250929-v1%3A0", "9d5ce01636558bcdceb6b50a8368a18b223f17748e33e99d8a54284bb27ce6dc"),
            (
                "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc123",
                "arn%3Aaws%3Abedrock%3Aus-east-1%3A123456789012%3Aapplication-inference-profile%2Fabc123",
                "95651b82dd0eb6bcdce84e3f8800db2f5e455c28ac785aaa48d68abf4feb1200",
            ),
        ] {
            let url = converse_url("https://bedrock-runtime.us-east-1.amazonaws.com", model);
            let (host, path) = host_and_path(&url);
            assert_eq!((host, path), ("bedrock-runtime.us-east-1.amazonaws.com", format!("/model/{sent}/converse-stream").as_str()));
            assert_eq!(reqwest::Url::parse(&url).unwrap().path(), path, "that is what goes out");
            let h = sign("POST", host, path, &BTreeMap::new(), b"{}", "us-east-1", "bedrock", &creds, now);
            assert!(h.iter().any(|(k, v)| k == "authorization" && v.ends_with(&format!("Signature={signature}"))), "{model}: {h:?}");
        }
        assert_eq!(host_and_path("http://127.0.0.1:4566/aws/model/x"), ("127.0.0.1:4566", "/aws/model/x"));
    }

    #[test]
    fn a_profile_from_settings_goes_before_the_environment() {
        let file = std::env::temp_dir().join(format!("punibot-aws-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&file, "[default]\naws_access_key_id = AKIDDEFAULT\naws_secret_access_key = d\n\n[work]\naws_access_key_id = AKIDWORK\naws_secret_access_key = w\n").unwrap();
        let env = |vars: &'static [(&'static str, &'static str)]| move |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
        let keys = &[("AWS_ACCESS_KEY_ID", "AKIDENV"), ("AWS_SECRET_ACCESS_KEY", "e"), ("AWS_SESSION_TOKEN", "t"), ("AWS_PROFILE", "work")];
        let found = |named: Option<&str>, vars: &'static [(&'static str, &'static str)]| find_credentials(named, &file, env(vars)).map(|c| (c.access_key, c.session_token));
        let want = |key: &str, token: Option<&str>| Some((key.to_string(), token.map(str::to_string)));
        assert_eq!(found(Some("work"), keys), want("AKIDWORK", None), "neither the keys nor the token of the environment");
        assert_eq!(found(Some("nobody"), keys), None, "another account is not taken in its place");
        // Nothing named: the environment first, then the profile it names, then the default one.
        assert_eq!(found(None, keys), want("AKIDENV", Some("t")));
        assert_eq!(found(None, &[("AWS_PROFILE", "work")]), want("AKIDWORK", None));
        assert_eq!(found(None, &[]), want("AKIDDEFAULT", None));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn event_stream_frames_decode() {
        fn frame(event: &str, payload: &str) -> Vec<u8> {
            let mut headers = Vec::new();
            for (n, v) in [(":event-type", event), (":message-type", "event")] {
                headers.push(n.len() as u8);
                headers.extend_from_slice(n.as_bytes());
                headers.push(7);
                headers.extend_from_slice(&(v.len() as u16).to_be_bytes());
                headers.extend_from_slice(v.as_bytes());
            }
            let total = 12 + headers.len() + payload.len() + 4;
            let mut f = Vec::new();
            f.extend_from_slice(&(total as u32).to_be_bytes());
            f.extend_from_slice(&(headers.len() as u32).to_be_bytes());
            f.extend_from_slice(&[0; 4]);
            f.extend_from_slice(&headers);
            f.extend_from_slice(payload.as_bytes());
            f.extend_from_slice(&[0; 4]);
            f
        }
        let mut buf = frame("contentBlockDelta", r#"{"delta":{"text":"hi"}}"#);
        buf.extend(frame("messageStop", r#"{"stopReason":"end_turn"}"#));
        let a = decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!(a.headers[":event-type"], "contentBlockDelta");
        assert_eq!(String::from_utf8(a.payload).unwrap(), r#"{"delta":{"text":"hi"}}"#);
        let b = decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!(b.headers[":event-type"], "messageStop");
        assert!(decode_frame(&mut buf).unwrap().is_none());
    }

    #[test]
    fn converse_body_shape() {
        let mut c = crate::config::Config::default();
        c.agents.defaults.provider = "bedrock".into();
        c.agents.defaults.model = "anthropic.claude-sonnet-4".into();
        let rt = crate::config::resolve_model_runtime(&c, None);
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "t1", "type": "function", "function": {"name": "f", "arguments": "{\"a\":1}"}}]}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "ok"}),
        ];
        let tools = vec![json!({"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}})];
        let b = build_body(&rt, "sys", &msgs, &tools);
        assert_eq!(b["system"][0]["text"], "sys");
        assert_eq!(b["messages"][1]["content"][0]["toolUse"]["input"]["a"], 1);
        assert_eq!(b["messages"][2]["content"][0]["toolResult"]["toolUseId"], "t1");
        assert_eq!(b["toolConfig"]["tools"][0]["toolSpec"]["name"], "f");
    }

    #[test]
    fn a_claude_behind_an_id_is_known_by_its_preset() {
        let rt = |preset: &str, model: &str, effort: Option<&str>| {
            let mut c = crate::config::Config::default();
            let p = crate::config::ModelPresetConfig { model: model.into(), provider: "bedrock".into(), reasoning_effort: effort.map(Into::into), ..Default::default() };
            c.agents.defaults.model_presets.insert(preset.into(), p);
            crate::config::resolve_model_runtime(&c, Some(preset))
        };
        let limits = |rt: &ResolvedModelRuntime| (rt.context_window_tokens, rt.max_tokens);
        let levels = crate::providers::effort_levels;
        let id = "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/ab12cd34ef56";
        // The ARN has the name itself, whatever the preset is called.
        for arn in ["arn:aws:bedrock:us-east-1:123456789012:inference-profile/us.anthropic.claude-sonnet-4-5-20250929-v1:0", "arn:aws:bedrock:us-east-1::foundation-model/anthropic.claude-sonnet-4-5-20250929-v1:0"] {
            let r = rt("work", arn, Some("medium"));
            assert_eq!((build_body(&r, "", &[], &[])["additionalModelRequestFields"]["thinking"]["budget_tokens"].as_u64(), limits(&r)), (Some(8_192), (200_000, 64_000)), "{arn}");
        }
        // It has only an id.
        let r = rt("Claude Sonnet 4.5", id, Some("medium"));
        assert_eq!((build_body(&r, "", &[], &[])["additionalModelRequestFields"]["thinking"]["budget_tokens"].as_u64(), limits(&r)), (Some(8_192), (200_000, 64_000)));
        assert_eq!(r.model, id, "what is sent stays the ARN");
        let r = rt("claude-opus-4-7", id, None);
        let b = build_body(&r, "", &[], &[]);
        assert_eq!((b["additionalModelRequestFields"]["thinking"]["type"].as_str(), b["inferenceConfig"].get("temperature"), limits(&r).0), (Some("adaptive"), None, 1_000_000));
        assert_eq!(levels(&r), crate::effort::LEVELS);
        // Nobody says what it is, or it is another model: as ever.
        for (preset, model) in [("work", id), ("instead of claude", "arn:aws:bedrock:us-east-1::foundation-model/amazon.nova-pro-v1:0"), ("instead of claude", "amazon.nova-pro-v1:0")] {
            let r = rt(preset, model, Some("medium"));
            assert!(build_body(&r, "", &[], &[]).get("additionalModelRequestFields").is_none() && levels(&r).is_empty(), "{preset} {model}");
        }
        assert_eq!(limits(&rt("work", id, None)), (128_000, 16_384));
    }
}
