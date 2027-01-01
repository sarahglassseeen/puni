//! The models a provider offers, read from its `/models` endpoint, so
//! Settings can offer them by name.
//!
//! OpenAI-compatible providers (most of the registry, custom endpoints,
//! Ollama, LM Studio, Gemini's OpenAI endpoint) answer `GET {base}/models`
//! with `{"data": [{"id": …}]}`; Anthropic answers `GET /v1/models` with
//! the same shape behind `x-api-key`; Azure OpenAI uses `api-key` and
//! `/openai/v1/models`. Bedrock, Copilot, Codex and Grok sign-ins are not
//! listed.

use crate::config::{no_address, resolve_model_runtime, Config};
use crate::providers::client_for;
use serde_json::Value;
use std::time::Duration;

/// Whether `provider` can be listed at all (by backend).
pub fn can_list(provider: &str) -> bool {
    match crate::registry::find_provider_spec(provider) {
        Some(s) => matches!(s.backend, "openai_compat" | "anthropic" | "azure_openai" | "gemini_web" | "chatgpt" | "aizen"),
        None => true,
    }
}

/// The model ids `provider` offers, sorted. `cfg` supplies the provider's
/// key, base URL, headers, query and proxy (unsaved edits included, when the
/// caller passes them in).
pub async fn list_models(http: &reqwest::Client, cfg: &Config, provider: &str) -> Result<Vec<String>, String> {
    let provider = provider.trim();
    if provider.is_empty() || provider == "auto" {
        return Err("no provider chosen".into());
    }
    if !can_list(provider) {
        return Err("this provider does not list its models".into());
    }
    // Resolve as if this provider served the default model.
    let mut probe = cfg.clone();
    probe.agents.defaults.provider = provider.to_string();
    probe.agents.defaults.model = String::new();
    probe.agents.defaults.model_preset = None;
    let rt = resolve_model_runtime(&probe, None);
    if rt.backend == "gemini_web" {
        // The account's models come with its session.
        return crate::gemini_web::list_models(http, &rt).await;
    }
    if rt.backend == "chatgpt" {
        // The plan's models, in the server's order (slugs are what requests take).
        return crate::oauth_chatgpt::list_models(http).await.map(|v| v.into_iter().map(|(slug, _)| slug).collect());
    }
    if rt.backend == "aizen" {
        let rt = crate::oauth::prepare_runtime(http, &rt).await.map_err(|e| e.message)?;
        let url = format!("{}/models", rt.api_base.trim_end_matches('/'));
        let listed: Result<Vec<String>, String> = async {
            let v: serde_json::Value = http.get(&url).bearer_auth(&rt.api_key).timeout(Duration::from_secs(20)).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
            Ok(v.get("data").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(str::to_string)).collect())
        }
        .await;
        // The plan's own models first (its loadout), then the catalogue.
        let mut out = crate::oauth_aizen::known_models();
        for m in listed.unwrap_or_default() {
            if !out.contains(&m) {
                out.push(m);
            }
        }
        return if out.is_empty() { Err("the Aizen gateway listed no models".into()) } else { Ok(out) };
    }
    let v = fetch(http, &rt).await?;
    crate::model_limits::note_listing(&rt, &v);
    Ok(parse_ids(&v))
}

/// The provider's `/models` answer as it is.
pub async fn fetch(http: &reqwest::Client, rt: &crate::config::ResolvedModelRuntime) -> Result<Value, String> {
    if let Some(why) = no_address(rt) {
        return Err(why);
    }
    let base = rt.api_base.trim_end_matches('/').to_string();
    let url = match rt.backend.as_str() {
        "anthropic" if base.ends_with("/v1") => format!("{base}/models?limit=1000"),
        "anthropic" => format!("{base}/v1/models?limit=1000"),
        "azure_openai" => format!("{base}/openai/v1/models"),
        _ => format!("{base}/models"),
    };
    let http = client_for(http, rt.proxy.as_deref()).map_err(|e| e.to_string())?;
    let mut req = http.get(&url).timeout(Duration::from_secs(20));
    for (k, v) in &rt.extra_headers {
        req = req.header(k, v);
    }
    if !rt.extra_query.is_empty() {
        req = req.query(&rt.extra_query.iter().collect::<Vec<_>>());
    }
    if !rt.api_key.is_empty() {
        req = match rt.backend.as_str() {
            "anthropic" => req.header("x-api-key", &rt.api_key).header("anthropic-version", "2023-06-01"),
            "azure_openai" => req.header("api-key", &rt.api_key),
            _ => req.bearer_auth(&rt.api_key),
        };
    } else if rt.backend == "anthropic" {
        req = req.header("anthropic-version", "2023-06-01");
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        let detail: String = text.chars().take(200).collect();
        return Err(format!("HTTP {}: {}", status.as_u16(), detail.trim()));
    }
    serde_json::from_str(&text).map_err(|e| format!("not JSON: {e}"))
}

/// Model ids from the usual list shapes: `data[].id`, `models[].id|name`,
/// or a bare array; Gemini's `models/` prefix is dropped.
pub fn parse_ids(v: &Value) -> Vec<String> {
    let items = v
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| v.get("models").and_then(Value::as_array))
        .or_else(|| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut ids: Vec<String> = items
        .iter()
        .filter_map(|m| match m {
            Value::String(s) => Some(s.clone()),
            _ => m.get("id").or_else(|| m.get("name")).or_else(|| m.get("model")).and_then(Value::as_str).map(str::to_string),
        })
        .map(|s| s.strip_prefix("models/").map(str::to_string).unwrap_or(s))
        .filter(|s| !s.trim().is_empty())
        .collect();
    ids.sort_by_key(|s| s.to_lowercase());
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderConfig;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn parses_the_usual_shapes() {
        assert_eq!(parse_ids(&json!({"data": [{"id": "b"}, {"id": "a"}, {"id": "a"}]})), vec!["a", "b"]);
        assert_eq!(parse_ids(&json!({"models": [{"name": "models/gemini-2.5-pro"}]})), vec!["gemini-2.5-pro"]);
        assert_eq!(parse_ids(&json!(["x", "y"])), vec!["x", "y"]);
        assert!(parse_ids(&json!({"error": "nope"})).is_empty());
    }

    #[test]
    fn sign_in_providers_are_not_listed() {
        assert!(can_list("openai"));
        assert!(can_list("anthropic"));
        assert!(can_list("my_endpoint"));
        assert!(!can_list("bedrock"));
        assert!(!can_list("github_copilot"));
    }

    /// One-shot HTTP server: returns the request head it saw.
    async fn serve_once(body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            sock.write_all(resp.as_bytes()).await.unwrap();
            head
        });
        (format!("http://{addr}/v1"), task)
    }

    #[tokio::test]
    async fn lists_a_custom_endpoint_with_its_key() {
        let (base, task) = serve_once(r#"{"object":"list","data":[{"id":"qwen3"},{"id":"llama-4"}]}"#).await;
        let mut cfg = Config::default();
        cfg.providers.insert(
            "my_box".into(),
            ProviderConfig { api_key: Some("sk-test".into()), api_base: Some(base), ..Default::default() },
        );
        let ids = list_models(&reqwest::Client::new(), &cfg, "my_box").await.unwrap();
        assert_eq!(ids, vec!["llama-4", "qwen3"]);
        let head = task.await.unwrap().to_lowercase();
        assert!(head.starts_with("get /v1/models "), "{head}");
        assert!(head.contains("authorization: bearer sk-test"), "{head}");
    }

    /// A key is there and no address yet: nothing goes out, not even to OpenAI.
    /// (A listener as the proxy stands in for the network.)
    #[tokio::test]
    async fn a_key_without_an_address_is_sent_to_nobody() {
        let net = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        net.set_nonblocking(true).unwrap();
        let mut cfg = Config::default();
        cfg.network.proxy = Some(format!("http://{}", net.local_addr().unwrap()));
        for name in ["my_gateway", "custom", "azure_openai", "vllm"] {
            cfg.providers.insert(name.into(), ProviderConfig { api_key: Some("typed".into()), use_proxy: true, ..Default::default() });
            let why = list_models(&reqwest::Client::new(), &cfg, name).await.unwrap_err();
            assert!(why.contains("https://api.openai.com/v1"), "{name} is told what to enter: {why}");
        }
        assert!(net.accept().is_err(), "somebody was asked");
    }

    #[tokio::test]
    async fn anthropic_uses_its_own_headers() {
        let (base, task) = serve_once(r#"{"data":[{"id":"claude-x"}]}"#).await;
        let mut cfg = Config::default();
        cfg.providers.insert(
            "anthropic".into(),
            ProviderConfig { api_key: Some("ak".into()), api_base: Some(base.trim_end_matches("/v1").to_string()), ..Default::default() },
        );
        let ids = list_models(&reqwest::Client::new(), &cfg, "anthropic").await.unwrap();
        assert_eq!(ids, vec!["claude-x"]);
        let head = task.await.unwrap().to_lowercase();
        assert!(head.starts_with("get /v1/models?limit=1000 "), "{head}");
        assert!(head.contains("x-api-key: ak") && head.contains("anthropic-version"), "{head}");
    }
}
