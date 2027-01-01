//! Gemini (`v1beta`) protocol: models, generateContent and its stream,
//! function calling through the bridge, music models, Veo-style video
//! operations and their file downloads, deep research and interactions.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::common::{self as c, Ev};
use super::http::{sse_event, Reply, Request};
use super::{error, jobs, provider_error, research, Api, Proto};
use crate::gemini_web::{self as gw, MediaError};

fn bad(msg: &str) -> Reply {
    error(Proto::Gemini, 400, "invalid_request_error", msg)
}

pub async fn route(api: &Arc<Api>, req: &Request, rest: &str) -> Option<Reply> {
    let m = req.method.as_str();
    if m == "GET" && rest == "/models" {
        return Some(models(api).await);
    }
    if let Some(r) = rest.strip_prefix("/models/") {
        if let Some((model, op)) = r.split_once("/operations/") {
            return (m == "GET").then(|| operation(api, req, model, op));
        }
        if let Some((model, action)) = r.rsplit_once(':') {
            if m != "POST" {
                return None;
            }
            return Some(match action {
                "generateContent" => generate(api, req, model, false).await,
                "streamGenerateContent" => generate(api, req, model, true).await,
                "predictLongRunning" => predict(api, req, model).await,
                "countTokens" => count_tokens(req),
                _ => return None,
            });
        }
        if m == "GET" {
            return Some(model_one(api, r).await);
        }
        return None;
    }
    if m == "GET" && rest.starts_with("/files/") {
        return Some(file(&req.path));
    }
    match (m, rest) {
        ("POST", "/deepresearch") => Some(research::run(api, req, false).await),
        ("POST", "/deepresearch/stream") => Some(research::run(api, req, true).await),
        ("POST", "/interactions") => Some(research::interaction_create(api, req).await),
        ("GET", r) if r.starts_with("/interactions/") => Some(research::interaction_get(&r["/interactions/".len()..])),
        _ => None,
    }
}

fn model_json(id: &str, display: &str) -> Value {
    json!({ "name": format!("models/{id}"), "displayName": display, "supportedGenerationMethods": ["generateContent", "streamGenerateContent"] })
}

async fn models(api: &Arc<Api>) -> Reply {
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Gemini, &e),
    };
    match client.models().await {
        Ok(ms) => Reply::json(200, &json!({ "models": ms.iter().map(|m| model_json(&m.id, &m.display)).collect::<Vec<_>>() })),
        Err(e) => provider_error(Proto::Gemini, &e),
    }
}

async fn model_one(api: &Arc<Api>, id: &str) -> Reply {
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Gemini, &e),
    };
    match client.resolve(id.trim_start_matches("models/")).await {
        Ok((m, _)) => Reply::json(200, &model_json(&m.id, &m.display)),
        Err(e) if e.kind == crate::providers::ErrorKind::BadRequest => error(Proto::Gemini, 404, "invalid_request_error", &e.message),
        Err(e) => provider_error(Proto::Gemini, &e),
    }
}

// ------------------------------------------------------------------ requests

fn get<'a>(v: &'a Value, snake: &str, camel: &str) -> Option<&'a Value> {
    v.get(camel).or_else(|| v.get(snake)).filter(|x| !x.is_null())
}

/// The prompt and attachments from `contents` + `systemInstruction`.
fn prompt_of(body: &Value) -> Result<(String, Vec<gw::InputFile>), String> {
    let mut out = String::new();
    let mut files = Vec::new();
    if let Some(si) = get(body, "system_instruction", "systemInstruction") {
        let sys: String = si.get("parts").and_then(Value::as_array).into_iter().flatten().filter_map(|p| p.get("text").and_then(Value::as_str)).map(|t| format!("{t} ")).collect();
        if !sys.trim().is_empty() {
            out.push_str(&format!("System: {}\n\n", sys.trim()));
        }
    }
    let contents = body.get("contents").and_then(Value::as_array).cloned().unwrap_or_default();
    let multi = contents.len() > 1;
    for content in &contents {
        let role = content.get("role").and_then(Value::as_str).unwrap_or("user");
        let mut prefixed = false;
        for (i, p) in content.get("parts").and_then(Value::as_array).into_iter().flatten().enumerate() {
            if p.get("thought").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(inline) = get(p, "inline_data", "inlineData") {
                let mime = get(inline, "mime_type", "mimeType").and_then(Value::as_str).unwrap_or("application/octet-stream");
                let raw = inline.get("data").and_then(Value::as_str).unwrap_or("");
                if !raw.is_empty() {
                    let data = c::decode_b64(raw).ok_or("decode inline_data: invalid base64")?;
                    let name = get(inline, "display_name", "displayName").and_then(Value::as_str);
                    files.push(c::input_file("inline", i + 1, mime, data, name));
                }
                continue;
            }
            let text = if let Some(t) = p.get("text").and_then(Value::as_str) {
                t.to_string()
            } else if let Some(fc) = get(p, "function_call", "functionCall") {
                let args = fc.get("args").map(Value::to_string).filter(|a| a != "null" && !a.is_empty()).unwrap_or_else(|| "{}".into());
                c::call_line(fc.get("name").and_then(Value::as_str).unwrap_or(""), fc.get("id").and_then(Value::as_str).unwrap_or(""), &args)
            } else if let Some(fr) = get(p, "function_response", "functionResponse") {
                let name = fr.get("name").and_then(Value::as_str).unwrap_or("");
                let id = fr.get("id").and_then(Value::as_str).unwrap_or(name);
                c::result_line(id, fr.get("response").map(Value::to_string).unwrap_or_default().trim())
            } else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            if multi && !prefixed {
                out.push_str(&format!("{}: ", c::role_of(role)));
                prefixed = true;
            }
            out.push_str(&text);
            out.push('\n');
        }
    }
    let prompt = out.trim().to_string();
    if prompt.is_empty() {
        if files.is_empty() {
            return Err("empty content".into());
        }
        return Ok((format!("[{} file(s) attached]", files.len()), files));
    }
    Ok((prompt, files))
}

/// Declared functions (as bridge tools), allowed names and whether a call is required.
fn tools_of(body: &Value) -> (Vec<Value>, bool) {
    let cfg = get(body, "tool_config", "toolConfig").and_then(|t| get(t, "function_calling_config", "functionCallingConfig"));
    let mode = cfg.and_then(|c| c.get("mode")).and_then(Value::as_str).unwrap_or("AUTO").to_uppercase();
    if mode == "NONE" {
        return (Vec::new(), false);
    }
    let allowed: Vec<&str> = cfg.and_then(|c| get(c, "allowed_function_names", "allowedFunctionNames")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let mut tools = Vec::new();
    for t in body.get("tools").and_then(Value::as_array).into_iter().flatten() {
        for d in get(t, "function_declarations", "functionDeclarations").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) = d.get("name").and_then(Value::as_str) else { continue };
            if !allowed.is_empty() && !allowed.contains(&name) {
                continue;
            }
            let params = d.get("parameters").or_else(|| d.get("parametersJsonSchema")).or_else(|| d.get("parameters_json_schema")).filter(|p| !p.is_null());
            tools.push(c::bridge_tool(name, d.get("description").and_then(Value::as_str).unwrap_or(""), params));
        }
    }
    let must = mode == "ANY" && !tools.is_empty();
    (tools, must)
}

fn count_tokens(req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let body = body.get("generateContentRequest").cloned().unwrap_or(body);
    match prompt_of(&body) {
        Ok((p, _)) => Reply::json(200, &json!({ "totalTokens": gw::estimate_tokens(&p) })),
        Err(e) => bad(&e),
    }
}

fn usage_json(u: (i64, i64)) -> Value {
    json!({ "promptTokenCount": u.0, "candidatesTokenCount": u.1, "totalTokenCount": u.0 + u.1 })
}

fn candidate(parts: Vec<Value>, finish: bool) -> Value {
    let mut cand = json!({ "index": 0, "content": { "role": "model", "parts": parts } });
    if finish {
        cand["finishReason"] = json!("STOP");
    }
    cand
}

/// The file parts of an answer: image links and canvas files.
fn file_parts(r: &gw::Reply) -> Vec<Value> {
    let mut parts: Vec<Value> = r
        .images
        .iter()
        .map(|i| {
            let mut fd = json!({ "fileUri": i.url });
            if !i.mime.is_empty() {
                fd["mimeType"] = json!(i.mime);
            }
            json!({ "fileData": fd })
        })
        .collect();
    for cv in &r.canvases {
        let name = if cv.file_name.is_empty() { cv.id.clone() } else { cv.file_name.clone() };
        parts.push(json!({ "inlineData": { "mimeType": cv.mime(), "data": c::b64(cv.source().as_bytes()), "displayName": name } }));
    }
    parts
}

async fn generate(api: &Arc<Api>, req: &Request, model: &str, stream: bool) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let model = model.trim_start_matches("models/").to_string();
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Gemini, &e),
    };
    if let Err(e) = client.resolve(&model).await {
        return if e.kind == crate::providers::ErrorKind::BadRequest { bad(&e.message) } else { provider_error(Proto::Gemini, &e) };
    }
    let (prompt, files) = match prompt_of(&body) {
        Ok(v) => v,
        Err(e) if e == "empty content" => return bad(&e),
        Err(e) => return error(Proto::Gemini, 500, "api_error", &e),
    };
    let sse = req.query_param("alt").as_deref() == Some("sse");

    // Music models answer with the song.
    if gw::is_music_model(&model) {
        let result = client.generate_music(&prompt, &model, gw::MusicConfig::default(), Duration::from_secs(300)).await;
        let resp = match result {
            Ok(r) => {
                let mut parts = Vec::new();
                if !r.text.trim().is_empty() {
                    parts.push(json!({ "text": r.text.trim() }));
                }
                let mut inline = json!({ "mimeType": if r.audio.mime.is_empty() { "audio/mpeg" } else { &r.audio.mime }, "data": c::b64(&r.data) });
                if !r.audio.file_name.is_empty() {
                    inline["displayName"] = json!(r.audio.file_name);
                }
                parts.push(json!({ "inlineData": inline }));
                json!({ "candidates": [candidate(parts, true)], "usageMetadata": { "totalTokenCount": 0 } })
            }
            Err(e) => return error(Proto::Gemini, 500, "api_error", &e.to_string()),
        };
        return if stream { one_frame(resp, sse) } else { Reply::json(200, &resp) };
    }

    let effort = get(&body, "generation_config", "generationConfig")
        .and_then(|g| get(g, "thinking_config", "thinkingConfig"))
        .and_then(|t| get(t, "thinking_level", "thinkingLevel").and_then(Value::as_str).map(str::to_lowercase).or_else(|| t.get("thinkingBudget").and_then(Value::as_i64).map(|b| if b > 8192 { "high".into() } else if b > 1024 { "medium".into() } else { "low".into() })));
    let opts = gw::Options { model: model.clone(), effort, files, ..Default::default() };
    let (tools, must_call) = tools_of(&body);

    if !tools.is_empty() {
        let (g, calls, content, p) = match c::generate_with_tools(&client, &prompt, &tools, must_call, &opts).await {
            Ok(v) => v,
            Err(e) => return error(Proto::Gemini, 500, "api_error", &e.message),
        };
        let mut parts = Vec::new();
        if !g.reply.reasoning.is_empty() {
            parts.push(json!({ "text": g.reply.reasoning, "thought": true }));
        }
        if calls.is_empty() {
            parts.push(json!({ "text": content }));
        }
        for tc in &calls {
            let args: Value = serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
            parts.push(json!({ "functionCall": { "name": tc.name, "args": args } }));
        }
        let resp = json!({ "candidates": [candidate(parts, true)], "usageMetadata": usage_json(c::usage(&p, &g.reply)), "modelVersion": g.model });
        return if stream { one_frame(resp, sse) } else { Reply::json(200, &resp) };
    }

    if !stream {
        return match c::generate(&client, &prompt, &opts, None).await {
            Ok((g, _)) => {
                let mut parts = Vec::new();
                if !g.reply.reasoning.is_empty() {
                    parts.push(json!({ "text": g.reply.reasoning, "thought": true }));
                }
                let text = gw::clean_generated_text(&g.reply.text);
                if !text.is_empty() {
                    parts.push(json!({ "text": text }));
                }
                parts.extend(file_parts(&g.reply));
                if parts.is_empty() {
                    parts.push(json!({ "text": "" }));
                }
                Reply::json(200, &json!({ "candidates": [candidate(parts, true)], "usageMetadata": usage_json(c::usage(&prompt, &g.reply)), "modelVersion": g.model }))
            }
            Err(e) => error(Proto::Gemini, 500, "api_error", &e.message),
        };
    }

    // Live stream: thought and text parts as they arrive.
    let (reply, tx) = c::pipe(if sse { "text/event-stream" } else { "application/json" });
    tokio::spawn(async move {
        let mut first = true;
        let mut frame = |v: Value| -> bool {
            let bytes = if sse {
                sse_event(None, &v)
            } else {
                let mut b = if first { b"[".to_vec() } else { b",\r\n".to_vec() };
                b.extend_from_slice(v.to_string().as_bytes());
                b
            };
            first = false;
            tx.send(bytes).is_ok()
        };
        let mut thought = false;
        let result = {
            let mut emit = |ev: Ev| match ev {
                Ev::Reasoning(r) => {
                    thought = true;
                    frame(json!({ "candidates": [candidate(vec![json!({ "text": r, "thought": true })], false)] }))
                }
                Ev::Text(t) => frame(json!({ "candidates": [candidate(vec![json!({ "text": t })], false)] })),
            };
            c::generate(&client, &prompt, &opts, Some(&mut emit)).await
        };
        match result {
            Ok((g, sent)) => {
                if !thought && !g.reply.reasoning.is_empty() {
                    frame(json!({ "candidates": [candidate(vec![json!({ "text": g.reply.reasoning, "thought": true })], false)] }));
                }
                let rest = c::remainder(&sent, &gw::clean_generated_text(&g.reply.text));
                for piece in c::split_chunks(&rest) {
                    if !frame(json!({ "candidates": [candidate(vec![json!({ "text": piece })], false)] })) {
                        return;
                    }
                    c::pace().await;
                }
                let parts = file_parts(&g.reply);
                frame(json!({ "candidates": [candidate(parts, true)], "usageMetadata": usage_json(c::usage(&prompt, &g.reply)), "modelVersion": g.model }));
            }
            Err(e) => {
                frame(json!({ "error": { "message": e.message, "type": "api_error" } }));
            }
        }
        if !sse {
            let _ = tx.send(if first { b"[]".to_vec() } else { b"]".to_vec() });
        }
    });
    reply
}

/// A whole answer as a one-frame stream.
fn one_frame(v: Value, sse: bool) -> Reply {
    if sse {
        Reply::bytes(200, "text/event-stream", sse_event(None, &v))
    } else {
        Reply::json(200, &Value::Array(vec![v]))
    }
}

// ------------------------------------------------------------------ video operations

fn op_error(e: &MediaError) -> Value {
    let (code, status) = match e.code.as_str() {
        "quota_exceeded" => (8, "RESOURCE_EXHAUSTED"),
        "refused" => (3, "INVALID_ARGUMENT"),
        "timeout" => (4, "DEADLINE_EXCEEDED"),
        _ => (13, "INTERNAL"),
    };
    json!({ "code": code, "message": e.to_string(), "status": status })
}

fn video_error(e: &MediaError) -> Reply {
    let kind = match e.code.as_str() {
        "invalid_request" | "not_ready" => "invalid_request_error",
        "busy" => "rate_limit_error",
        "not_found" => "not_found",
        _ => "internal_error",
    };
    let status = match e.code.as_str() {
        "invalid_request" => 400,
        "busy" => 429,
        "not_found" => 404,
        "not_ready" => 409,
        _ => 500,
    };
    error(Proto::Gemini, status, kind, &e.to_string())
}

async fn predict(api: &Arc<Api>, req: &Request, model: &str) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let instances = body.get("instances").and_then(Value::as_array).cloned().unwrap_or_default();
    if instances.len() != 1 {
        return bad("exactly one instance is required");
    }
    let inst = &instances[0];
    if inst.get("image").is_some_and(|v| !v.is_null()) || inst.get("video").is_some_and(|v| !v.is_null()) {
        return bad("image and video inputs are not supported; only text-to-video is available");
    }
    let params = body.get("parameters").cloned().unwrap_or(Value::Null);
    if params.get("sampleCount").and_then(Value::as_i64).is_some_and(|n| n > 1) {
        return bad("only one video per request is supported (sampleCount must be 1)");
    }
    let aspect = match gw::parse_aspect("", params.get("aspectRatio").and_then(Value::as_str).unwrap_or("")) {
        Ok(a) => a,
        Err(e) => return bad(&e),
    };
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Gemini, &e),
    };
    let model = model.trim_start_matches("models/").to_string();
    let prompt = inst.get("prompt").and_then(Value::as_str).unwrap_or("");
    match jobs::start(client, prompt, &model, aspect, Duration::from_secs(api.settings.video_timeout_minutes * 60)).await {
        Ok(j) => Reply::json(200, &json!({ "name": format!("models/{model}/operations/{}", j.id), "done": false })),
        Err(e) => video_error(&e),
    }
}

fn operation(api: &Arc<Api>, req: &Request, model: &str, op: &str) -> Reply {
    let j = match jobs::get(op) {
        Ok(j) => j,
        Err(e) => return video_error(&e),
    };
    let model = model.trim_start_matches("models/");
    let mut v = json!({ "name": format!("models/{model}/operations/{}", j.id), "done": j.status != "in_progress" });
    if !j.conversation_id.is_empty() {
        v["metadata"] = json!({ "conversationId": j.conversation_id });
    }
    match j.status {
        "completed" => {
            v["response"] = json!({
                "@type": "type.googleapis.com/google.ai.generativelanguage.v1beta.PredictLongRunningResponse",
                "generateVideoResponse": { "generatedSamples": [{ "video": { "uri": format!("{}/gemini/v1beta/files/{}:download?alt=media", api.settings.address_for(req), j.id), "encoding": "video/mp4" } }] }
            });
        }
        "failed" => {
            v["error"] = j.error.as_ref().map(op_error).unwrap_or_else(|| json!({ "code": 13, "message": "video generation failed", "status": "INTERNAL" }));
        }
        _ => {}
    }
    Reply::json(200, &v)
}

fn file(path: &str) -> Reply {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"files/([a-z0-9]+):download").unwrap());
    let Some(id) = RE.captures_iter(path).last().map(|c| c[1].to_string()) else {
        return error(Proto::Gemini, 404, "not_found", "file not found");
    };
    match jobs::content(&id) {
        Ok(j) => Reply::bytes(200, &j.mime(), (*j.data).clone()).with_header("Content-Disposition", &format!("attachment; filename=\"{id}.mp4\"")),
        Err(e) => video_error(&e),
    }
}
