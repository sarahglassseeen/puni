//! OpenAI protocol: models, chat completions (streaming, tools, JSON mode,
//! canvases), image generation, music as `audio/speech`, and video jobs.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::common::{self as c, Ev, Turn};
use super::http::{sse_event, Reply, Request};
use super::{error, jobs, provider_error, Api, Proto};
use crate::gemini_web::{self as gw, MediaError};

fn bad(msg: &str) -> Reply {
    error(Proto::OpenAi, 400, "invalid_request_error", msg)
}

pub async fn route(api: &Arc<Api>, req: &Request, rest: &str) -> Option<Reply> {
    let m = req.method.as_str();
    Some(match (m, rest) {
        ("GET", "/models") => models(api).await,
        ("GET", r) if r.starts_with("/models/") => model(api, &r["/models/".len()..]).await,
        ("POST", "/chat/completions") => chat(api, req).await,
        ("POST", "/images/generations") => images(api, req).await,
        ("POST", "/audio/speech") => speech(api, req).await,
        ("POST", "/videos") => video_create(api, req).await,
        ("GET", "/videos") => video_list(),
        (_, r) if r.starts_with("/videos/") => {
            let tail = &r["/videos/".len()..];
            match (m, tail.strip_suffix("/content")) {
                ("GET", Some(id)) => video_content(req, id),
                ("GET", None) => video_get(tail),
                ("DELETE", None) => video_delete(tail),
                _ => return None,
            }
        }
        _ => return None,
    })
}

// ------------------------------------------------------------------ models

fn model_json(m: &gw::Model, created: i64) -> Value {
    json!({ "id": m.id, "object": "model", "created": created, "owned_by": "google", "display_name": m.display })
}

async fn models(api: &Arc<Api>) -> Reply {
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    match client.models().await {
        Ok(ms) => {
            let now = c::now();
            let mut data: Vec<Value> = ms.iter().map(|m| model_json(m, now)).collect();
            // The tool variants are models too.
            for m in &ms {
                for (suffix, label) in [("-canvas", " (Canvas)"), ("-music", " (Music)")] {
                    data.push(json!({ "id": format!("{}{suffix}", m.id), "object": "model", "created": now, "owned_by": "google", "display_name": format!("{}{label}", m.display) }));
                }
            }
            Reply::json(200, &json!({ "object": "list", "data": data }))
        }
        Err(e) => provider_error(Proto::OpenAi, &e),
    }
}

async fn model(api: &Arc<Api>, id: &str) -> Reply {
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    match client.resolve(id).await {
        Ok((m, tool)) => {
            let (suffix, label) = match tool {
                gw::Tool::Canvas => ("-canvas", " (Canvas)"),
                gw::Tool::Music(_) => ("-music", " (Music)"),
                _ => ("", ""),
            };
            Reply::json(200, &json!({ "id": format!("{}{suffix}", m.id), "object": "model", "created": c::now(), "owned_by": "google", "display_name": format!("{}{label}", m.display) }))
        }
        Err(e) if e.kind == crate::providers::ErrorKind::BadRequest => error(Proto::OpenAi, 404, "invalid_request_error", &e.message),
        Err(e) => provider_error(Proto::OpenAi, &e),
    }
}

// ------------------------------------------------------------------ chat completions

/// Messages to turns and attachments (data URLs only; remote images are skipped).
fn parse_messages(msgs: &[Value]) -> Result<(Vec<Turn>, Vec<gw::InputFile>), String> {
    let mut turns = Vec::new();
    let mut files = Vec::new();
    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let mut text = String::new();
        let mut attached = 0;
        match m.get("content").unwrap_or(&Value::Null) {
            Value::Null => {}
            Value::String(s) => text = s.clone(),
            Value::Array(parts) => {
                let mut texts = Vec::new();
                for p in parts {
                    match p.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" | "input_text" => {
                            if let Some(t) = p.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                                texts.push(t.to_string());
                            }
                        }
                        "image_url" | "input_image" => {
                            let url = p.get("image_url").and_then(|u| u.get("url").or(Some(u))).and_then(Value::as_str).unwrap_or("");
                            if let Some((mime, data)) = c::data_url(url) {
                                files.push(c::input_file("image", files.len() + 1, &mime, data, None));
                                attached += 1;
                            }
                        }
                        "file" | "input_file" => {
                            let f = p.get("file").unwrap_or(p);
                            let name = f.get("filename").and_then(Value::as_str);
                            let raw = f.get("file_data").and_then(Value::as_str).unwrap_or("");
                            let decoded = c::data_url(raw).or_else(|| c::decode_b64(raw).filter(|d| !d.is_empty()).map(|d| ("application/octet-stream".to_string(), d)));
                            if let Some((mime, data)) = decoded {
                                files.push(c::input_file("file", files.len() + 1, &mime, data, name));
                                attached += 1;
                            }
                        }
                        _ => {}
                    }
                }
                text = texts.join("\n");
            }
            other => return Err(format!("unsupported messages.content format: {other}")),
        }
        if let Some(id) = m.get("tool_call_id").and_then(Value::as_str) {
            text = c::result_line(id, &text);
        }
        let calls: Vec<String> = m
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|tc| {
                let f = tc.get("function").unwrap_or(&Value::Null);
                let args = f.get("arguments").map(|a| a.as_str().map(str::to_string).unwrap_or_else(|| a.to_string())).unwrap_or_default();
                c::call_line(f.get("name").and_then(Value::as_str).unwrap_or(""), tc.get("id").and_then(Value::as_str).unwrap_or(""), &args)
            })
            .collect();
        if !calls.is_empty() {
            let joined = calls.join("\n");
            text = if text.trim().is_empty() { joined } else { format!("{text}\n{joined}") };
        }
        turns.push(Turn { role: c::role_of(role), text, files: attached });
    }
    Ok((turns, files))
}

/// One SSE chunk of a completion.
struct Out {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    id: String,
    created: i64,
    model: String,
    role_sent: bool,
    reasoning_sent: bool,
}

impl Out {
    fn send(&mut self, mut delta: Value, finish: Option<&str>) -> bool {
        if !self.role_sent && delta.as_object().is_some_and(|d| !d.is_empty()) {
            delta["role"] = json!("assistant");
            self.role_sent = true;
        }
        if delta.get("reasoning_content").is_some() {
            self.reasoning_sent = true;
        }
        let mut choice = json!({ "index": 0, "delta": delta });
        if let Some(f) = finish {
            choice["finish_reason"] = json!(f);
        }
        let chunk = json!({ "id": self.id, "object": "chat.completion.chunk", "created": self.created, "model": self.model, "choices": [choice] });
        self.tx.send(sse_event(None, &chunk)).is_ok()
    }

    async fn text(&mut self, key: &str, text: &str) -> bool {
        for piece in c::split_chunks(text) {
            if !self.send(json!({ key: piece }), None) {
                return false;
            }
            c::pace().await;
        }
        true
    }

    fn done(&self) {
        let _ = self.tx.send(b"data: [DONE]\n\n".to_vec());
    }

    fn fail(&self, model: &str, message: &str) {
        let chunk = json!({
            "id": format!("chatcmpl-err-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)),
            "object": "chat.completion.chunk", "created": c::now(), "model": model,
            "choices": [{ "index": 0, "delta": { "content": format!("[ERROR] {message}") }, "finish_reason": "stop" }]
        });
        let _ = self.tx.send(sse_event(None, &chunk));
        self.done();
    }
}

fn call_json(tc: &crate::providers::ToolCall) -> Value {
    json!({ "id": tc.id, "type": "function", "function": { "name": tc.name, "arguments": tc.arguments } })
}

/// The finished answer of a chat completion.
struct Answer {
    content: String,
    reasoning: String,
    calls: Vec<crate::providers::ToolCall>,
    canvases: Vec<Value>,
    model: String,
    usage: (i64, i64),
}

async fn chat(api: &Arc<Api>, req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    if msgs.is_empty() {
        return bad("messages array cannot be empty");
    }
    if body.get("max_tokens").and_then(Value::as_i64).is_some_and(|n| n < 0) {
        return bad("max_tokens must be non-negative");
    }
    if body.get("temperature").and_then(Value::as_f64).is_some_and(|t| !(0.0..=2.0).contains(&t)) {
        return bad("temperature must be between 0 and 2");
    }
    let effort = match c::effort(body.get("reasoning_effort").and_then(Value::as_str)) {
        Ok(e) => e,
        Err(e) => return bad(&format!("invalid reasoning_effort: {e}")),
    };
    let (turns, files) = match parse_messages(&msgs) {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    if turns.iter().all(|t| t.text.trim().is_empty() && t.files == 0) {
        return bad("all messages have empty content");
    }
    let requested = body.get("model").and_then(Value::as_str).unwrap_or("").to_string();
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    let (m, tool) = match client.resolve(&requested).await {
        Ok(v) => v,
        Err(e) if e.kind == crate::providers::ErrorKind::BadRequest => return bad(&e.message),
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    let model_name = match tool {
        gw::Tool::Canvas => format!("{}-canvas", m.id),
        gw::Tool::Music(_) => format!("{}-music", m.id),
        _ => m.id.clone(),
    };

    // Tools: tool_choice "none" turns them off; "required" or a function forces a call.
    let mut tools: Vec<Value> = body.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
    let choice = body.get("tool_choice").cloned().unwrap_or(Value::Null);
    let (mode, forced) = match &choice {
        Value::String(s) => (s.as_str().to_string(), None),
        Value::Object(o) if o.get("type").and_then(Value::as_str) == Some("function") => ("function".to_string(), o.get("function").and_then(|f| f.get("name")).and_then(Value::as_str).map(str::to_string)),
        _ => ("auto".to_string(), None),
    };
    if let Some(name) = &forced {
        tools.retain(|t| t.get("function").and_then(|f| f.get("name")).and_then(Value::as_str) == Some(name));
    }
    let use_tools = !tools.is_empty() && mode != "none";
    let must_call = use_tools && (mode == "required" || mode == "function");
    let json_mode = c::json_mode(body.get("response_format"));
    let conversation = c::build_prompt(&turns, "");
    let opts = gw::Options { model: requested.clone(), effort, files, tool: None, download_images: false, bridge: false };
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let include_usage = body.get("stream_options").and_then(|o| o.get("include_usage")).and_then(Value::as_bool).unwrap_or(false);

    if !stream {
        return match answer(&client, &conversation, &opts, use_tools, &tools, must_call, json_mode.as_ref(), None).await {
            Ok(a) => Reply::json(200, &completion(&a, &requested)),
            Err(e) => provider_error(Proto::OpenAi, &e),
        };
    }
    let (reply, tx) = c::pipe("text/event-stream");
    let mut out = Out { tx, id: format!("chatcmpl-{}", c::now()), created: c::now(), model: model_name, role_sent: false, reasoning_sent: false };
    tokio::spawn(async move {
        // Plain chat streams live; tools and JSON need the whole reply first.
        let live = !use_tools && json_mode.is_none();
        let result = if live {
            let mut emit = |ev: Ev| match ev {
                Ev::Reasoning(r) => out.send(json!({ "reasoning_content": r }), None),
                Ev::Text(t) => out.send(json!({ "content": t }), None),
            };
            answer(&client, &conversation, &opts, false, &tools, false, None, Some(&mut emit)).await
        } else {
            answer(&client, &conversation, &opts, use_tools, &tools, must_call, json_mode.as_ref(), None).await
        };
        let a = match result {
            Ok(a) => a,
            Err(e) => return out.fail(&requested, &e.message),
        };
        if !a.calls.is_empty() {
            for (i, tc) in a.calls.iter().enumerate() {
                let mut call = call_json(tc);
                call["index"] = json!(i);
                if !out.send(json!({ "tool_calls": [call] }), None) {
                    return;
                }
            }
            out.send(json!({}), Some("tool_calls"));
        } else {
            if !out.reasoning_sent && !a.reasoning.is_empty() && !out.text("reasoning_content", &a.reasoning).await {
                return;
            }
            if !out.text("content", &a.content).await {
                return;
            }
            let mut last = json!({});
            if !a.canvases.is_empty() {
                last["canvases"] = Value::Array(a.canvases.clone());
            }
            // The final chunk carries no role.
            out.role_sent = true;
            out.send(last, Some("stop"));
        }
        if include_usage {
            let u = json!({ "id": out.id, "object": "chat.completion.chunk", "created": out.created, "model": out.model, "choices": [],
                "usage": { "prompt_tokens": a.usage.0, "completion_tokens": a.usage.1, "total_tokens": a.usage.0 + a.usage.1 } });
            let _ = out.tx.send(sse_event(None, &u));
        }
        out.done();
    });
    reply
}

/// Generate the answer: through the tool bridge, in JSON mode, or as text
/// (live through `emit`; `Answer::content` is then only what is left to send).
#[allow(clippy::too_many_arguments)]
async fn answer(
    client: &gw::Client,
    conversation: &str,
    opts: &gw::Options,
    use_tools: bool,
    tools: &[Value],
    must_call: bool,
    json_mode: Option<&Option<Value>>,
    emit: Option<&mut (dyn FnMut(Ev) -> bool + Send)>,
) -> Result<Answer, crate::providers::ProviderError> {
    if conversation.trim().is_empty() && opts.files.is_empty() {
        return Err(crate::providers::ProviderError::new(crate::providers::ErrorKind::BadRequest, "no valid content in messages"));
    }
    if use_tools {
        let bridge: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let f = t.get("function")?;
                Some(c::bridge_tool(f.get("name")?.as_str()?, f.get("description").and_then(Value::as_str).unwrap_or(""), f.get("parameters")))
            })
            .collect();
        let mut prompt_note = conversation.to_string();
        if let Some(schema) = json_mode {
            prompt_note.push_str(&format!(
                "\n\n(When the agent answers with text, the text must be JSON only{}.)",
                schema.as_ref().map(|s| format!(", matching this JSON Schema: {s}")).unwrap_or_default()
            ));
        }
        let (g, calls, content, prompt) = c::generate_with_tools(client, &prompt_note, &bridge, must_call, opts).await?;
        return Ok(Answer { usage: c::usage(&prompt, &g.reply), reasoning: g.reply.reasoning.clone(), content, calls, canvases: Vec::new(), model: g.model });
    }
    if let Some(schema) = json_mode {
        let prompt = c::json_prompt(schema.as_ref(), conversation);
        let (g, _) = c::generate(client, &prompt, opts, None).await?;
        let usage = c::usage(&prompt, &g.reply);
        let mut content = g.reply.text.clone();
        match c::validate_json(&content, schema.as_ref()) {
            Ok(v) => content = v.to_string(),
            Err(why) => {
                if let Ok((g2, _)) = c::generate(client, &c::json_repair(&prompt, &why, schema.as_ref()), opts, None).await {
                    if let Ok(v) = c::validate_json(&g2.reply.text, schema.as_ref()) {
                        content = v.to_string();
                    }
                }
            }
        }
        return Ok(Answer { content, reasoning: g.reply.reasoning, calls: Vec::new(), canvases: Vec::new(), model: g.model, usage });
    }
    let live = emit.is_some();
    let (g, sent) = c::generate(client, conversation, opts, emit).await?;
    let usage = c::usage(conversation, &g.reply);
    let full = c::with_images(&gw::clean_generated_text(&g.reply.text), &g.reply.images);
    let content = if live { c::remainder(&sent, &full) } else { full };
    Ok(Answer { content, reasoning: g.reply.reasoning.clone(), calls: Vec::new(), canvases: g.reply.canvases.iter().map(gw::Canvas::file_json).collect(), model: g.model, usage })
}

fn completion(a: &Answer, requested: &str) -> Value {
    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if !a.content.is_empty() || a.calls.is_empty() {
        message.insert("content".into(), json!(a.content));
    }
    if !a.reasoning.is_empty() {
        message.insert("reasoning_content".into(), json!(a.reasoning));
    }
    if !a.calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(a.calls.iter().map(call_json).collect()));
    }
    if !a.canvases.is_empty() {
        message.insert("canvases".into(), Value::Array(a.canvases.clone()));
    }
    let mut v = json!({
        "id": format!("chatcmpl-{}", c::now()),
        "object": "chat.completion",
        "created": c::now(),
        "model": a.model,
        "choices": [{ "index": 0, "message": Value::Object(message), "finish_reason": if a.calls.is_empty() { "stop" } else { "tool_calls" } }],
        "usage": { "prompt_tokens": a.usage.0, "completion_tokens": a.usage.1, "total_tokens": a.usage.0 + a.usage.1 }
    });
    if !requested.is_empty() && requested != a.model {
        v["requested_model"] = json!(requested);
    }
    v
}

// ------------------------------------------------------------------ images

async fn images(api: &Arc<Api>, req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if prompt.is_empty() {
        return bad("prompt is required");
    }
    let n = body.get("n").and_then(Value::as_i64).unwrap_or(1);
    if n > 10 {
        return bad("n must be between 1 and 10");
    }
    let n = n.max(1) as usize;
    let want_b64 = body.get("response_format").and_then(Value::as_str).is_some_and(|f| f.eq_ignore_ascii_case("b64_json"));
    let size = body.get("size").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut text = format!("Generate an image from this prompt. Return the generated image, not only a text description.\n\nPrompt: {prompt}");
    if !size.is_empty() {
        text.push_str(&format!("\nRequested size/aspect: {size}"));
    }
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    let opts = gw::Options { model: body.get("model").and_then(Value::as_str).unwrap_or("").to_string(), download_images: want_b64, tool: Some(gw::Tool::Chat), ..Default::default() };
    let mut data = Vec::new();
    while data.len() < n {
        let g = match tokio::time::timeout(Duration::from_secs(600), c::generate(&client, &text, &opts, None)).await {
            Err(_) => return error(Proto::OpenAi, 504, "api_error", "image generation timed out"),
            Ok(Err(e)) => return provider_error(Proto::OpenAi, &e),
            Ok(Ok((g, _))) => g,
        };
        let made: Vec<&gw::Image> = g.reply.images.iter().filter(|i| i.generated).collect();
        if made.is_empty() {
            return error(Proto::OpenAi, 500, "api_error", "provider returned no generated images");
        }
        for img in made {
            if data.len() >= n {
                break;
            }
            if want_b64 {
                if img.b64.is_empty() {
                    return error(Proto::OpenAi, 500, "api_error", "provider returned image metadata without image bytes");
                }
                data.push(json!({ "b64_json": img.b64, "revised_prompt": prompt }));
            } else {
                data.push(json!({ "url": img.url, "revised_prompt": prompt }));
            }
        }
    }
    Reply::json(200, &json!({ "created": c::now(), "data": data }))
}

// ------------------------------------------------------------------ music

pub fn media_error(proto: Proto, e: &MediaError) -> Reply {
    let kind = match e.code.as_str() {
        "invalid_request" | "not_found" | "not_ready" => "invalid_request_error",
        "busy" => "rate_limit_error",
        _ => "api_error",
    };
    let mut err = json!({ "message": e.to_string(), "type": kind });
    if kind == "api_error" {
        err["code"] = json!(e.code);
    }
    match proto {
        Proto::Claude => Reply::json(e.status(), &json!({ "type": "error", "error": err })),
        _ => Reply::json(e.status(), &json!({ "error": err })),
    }
}

async fn speech(api: &Arc<Api>, req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    if body.get("stream_format").and_then(Value::as_str) == Some("sse") {
        return bad("stream_format sse is not supported; music is returned as one audio file");
    }
    let s = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let mut prompt = s("input");
    let instructions = s("instructions");
    if !prompt.is_empty() && !instructions.is_empty() {
        prompt = format!("{prompt}\n\nStyle: {instructions}");
    }
    let voice = body.get("voice").and_then(|v| v.as_str().or_else(|| v.get("id").and_then(Value::as_str))).unwrap_or("").to_lowercase();
    let cfg = gw::MusicConfig { length: s("length"), genre: s("genre"), vocals: if voice == "instrumental" || voice == "vocals" { voice } else { String::new() } };
    let model = s("model");
    let lower = model.to_lowercase();
    let model = if lower.starts_with("tts") || lower.contains("-tts") { String::new() } else { model };
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    match client.generate_music(&prompt, &model, cfg, Duration::from_secs(300)).await {
        Ok(r) => Reply::bytes(200, if r.audio.mime.is_empty() { "audio/mpeg" } else { &r.audio.mime }, r.data),
        Err(e) => media_error(Proto::OpenAi, &e),
    }
}

// ------------------------------------------------------------------ videos

fn video_json(j: &jobs::Job) -> Value {
    let mut v = json!({
        "id": format!("video_{}", j.id),
        "object": "video",
        "model": j.model,
        "status": j.status,
        "progress": j.progress(),
        "created_at": j.created_at,
        "completed_at": j.completed_at,
        "expires_at": j.expires_at(),
        "prompt": j.prompt,
        "seconds": j.seconds(),
        "size": j.size(),
        "error": j.error.as_ref().map(|e| json!({ "code": e.code, "message": e.message })),
    });
    if !j.conversation_id.is_empty() {
        v["conversation_id"] = json!(j.conversation_id);
    }
    if j.status == "completed" {
        v["content_url"] = json!(format!("/openai/v1/videos/video_{}/content", j.id));
    }
    if !j.message.is_empty() {
        v["message"] = json!(j.message);
    }
    v
}

async fn video_create(api: &Arc<Api>, req: &Request) -> Reply {
    let ct = req.header("content-type").unwrap_or("").to_lowercase();
    let fields: Value = if ct.starts_with("multipart/form-data") {
        match multipart_fields(req) {
            Ok(f) => f,
            Err(e) => return bad(&e),
        }
    } else {
        match req.json() {
            Ok(v) => v,
            Err(e) => return bad(&e),
        }
    };
    let s = |k: &str| fields.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let aspect = match gw::parse_aspect(&s("size"), &s("aspect_ratio")) {
        Ok(a) => a,
        Err(e) => return bad(&e),
    };
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::OpenAi, &e),
    };
    match jobs::start(client, &s("prompt"), &s("model"), aspect, Duration::from_secs(api.settings.video_timeout_minutes * 60)).await {
        Ok(j) => Reply::json(200, &video_json(&j)),
        Err(e) => media_error(Proto::OpenAi, &e),
    }
}

/// Text fields of a multipart form; a file field `input_reference` is refused.
fn multipart_fields(req: &Request) -> Result<Value, String> {
    let ct = req.header("content-type").unwrap_or("");
    let boundary = param(ct, "boundary").filter(|b| !b.is_empty()).ok_or("multipart body without a boundary")?;
    let body = String::from_utf8_lossy(&req.body);
    let mut out = Map::new();
    for part in body.split(&format!("--{boundary}")) {
        let Some((head, value)) = part.split_once("\r\n\r\n") else { continue };
        // (Not the only line there: OkHttp writes the length of each part too.)
        let about = head.lines().filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case("content-disposition")).map_or("", |(_, v)| v);
        let name = param(about, "name").unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        if name == "input_reference" || param(about, "filename").or_else(|| param(about, "filename*")).is_some() {
            return Err("input_reference is not supported; only text-to-video is available".into());
        }
        out.insert(name, json!(value.trim_end_matches("\r\n").to_string()));
    }
    Ok(Value::Object(out))
}

/// One value of a header such as `form-data; name="a;b"`. The names count in any
/// spelling, and in quotes a `\` stands before a sign that is meant as it is.
fn param(header: &str, name: &str) -> Option<String> {
    let mut all = vec![(String::new(), None::<String>)];
    let mut quoted = false;
    let mut signs = header.chars();
    while let Some(c) = signs.next() {
        let (key, value) = all.last_mut()?;
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => all.push(Default::default()),
            '=' if !quoted && value.is_none() => *value = Some(String::new()),
            c => value.as_mut().unwrap_or(key).push(if c == '\\' && quoted { signs.next()? } else { c }),
        }
    }
    all.into_iter().find(|(key, _)| key.trim().eq_ignore_ascii_case(name)).and_then(|(_, value)| value).map(|v| v.trim().to_string())
}

fn video_list() -> Reply {
    let all = jobs::list();
    let data: Vec<Value> = all.iter().map(video_json).collect();
    Reply::json(
        200,
        &json!({ "object": "list", "data": data, "first_id": all.first().map(|j| format!("video_{}", j.id)), "last_id": all.last().map(|j| format!("video_{}", j.id)), "has_more": false }),
    )
}

fn video_get(id: &str) -> Reply {
    match jobs::get(id.trim_start_matches("video_")) {
        Ok(j) => Reply::json(200, &video_json(&j)),
        Err(e) => media_error(Proto::OpenAi, &e),
    }
}

fn video_delete(id: &str) -> Reply {
    match jobs::delete(id.trim_start_matches("video_")) {
        Ok(()) => Reply::json(200, &json!({ "id": id, "object": "video.deleted", "deleted": true })),
        Err(e) => media_error(Proto::OpenAi, &e),
    }
}

fn video_content(req: &Request, id: &str) -> Reply {
    if let Some(v) = req.query_param("variant").filter(|v| !v.is_empty() && v != "video") {
        return bad(&format!("variant \"{v}\" is not available; only video is supported"));
    }
    match jobs::content(id.trim_start_matches("video_")) {
        Ok(j) => Reply::bytes(200, &j.mime(), (*j.data).clone()).with_header("Content-Disposition", &format!("attachment; filename=\"{id}.mp4\"")),
        Err(e) => media_error(Proto::OpenAi, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_is_read_whoever_writes_it() {
        let read = |kind: &str, parts: &str| {
            let headers = vec![("content-type".to_string(), format!("multipart/form-data; {kind}"))];
            multipart_fields(&Request { headers, body: parts.as_bytes().to_vec(), ..Default::default() })
        };
        let about = "Content-Disposition: form-data; name=\"prompt\"\r\n";
        for head in [
            about.to_string(),
            // OkHttp 4 (until 0.7.2 "prompt is required"), and one that says the type first.
            format!("{about}Content-Length: 5\r\n"),
            format!("{about}Content-Type: text/plain; charset=utf-8\r\nContent-Length: 5\r\n"),
            format!("Content-Type: text/plain; name=other\r\n{about}"),
            "content-disposition:form-data;Name=prompt\r\n".to_string(),
        ] {
            let body = format!("--xyz\r\n{head}\r\na fox\r\n--xyz\r\nContent-Disposition: form-data; name=\"size\"\r\n\r\n1280x720\r\n--xyz--\r\n");
            for kind in ["boundary=xyz", "charset=utf-8; Boundary=\"xyz\""] {
                assert_eq!(read(kind, &body).unwrap(), json!({ "prompt": "a fox", "size": "1280x720" }), "{head}");
            }
        }
        // Signs with a meaning of their own, in quotes.
        assert_eq!(param(r#"form-data; name="a;b=\"c\\"; x"#, "name").as_deref(), Some(r#"a;b="c\"#));
        assert_eq!((param("form-data; name", "name"), param("", "name")), (None, None));
        // Files are refused, and a word of the text is no file.
        let file = "--xyz\r\nContent-Disposition: form-data; name=\"pic\"; filename=\"a.png\"\r\n\r\nPNG\r\n--xyz--";
        assert!(read("boundary=xyz", file).unwrap_err().contains("input_reference"));
        let text = "--xyz\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nfilename=a.png\r\n--xyz--";
        assert_eq!(read("boundary=xyz", text).unwrap(), json!({ "prompt": "filename=a.png" }));
        assert!(read("charset=utf-8", text).is_err());
    }
}
