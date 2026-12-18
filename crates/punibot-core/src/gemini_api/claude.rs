//! Claude (Anthropic Messages) protocol: models, messages (streaming, tool
//! use through the bridge, images and PDFs), token counting.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::common::{self as c, Ev, Turn};
use super::http::{sse_event, Reply, Request};
use super::{error, provider_error, Api, Proto};
use crate::gemini_web as gw;

fn bad(msg: &str) -> Reply {
    error(Proto::Claude, 400, "invalid_request_error", msg)
}

pub async fn route(api: &Arc<Api>, req: &Request, rest: &str) -> Option<Reply> {
    Some(match (req.method.as_str(), rest) {
        ("GET", "/models") => models(api).await,
        ("GET", r) if r.starts_with("/models/") => model(api, &r["/models/".len()..]).await,
        ("POST", "/messages") => messages(api, req).await,
        ("POST", "/messages/count_tokens") => count_tokens(req),
        _ => return None,
    })
}

fn model_json(id: &str, display: &str) -> Value {
    json!({ "id": id, "type": "model", "created_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true), "display_name": display })
}

async fn models(api: &Arc<Api>) -> Reply {
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Claude, &e),
    };
    match client.models().await {
        Ok(ms) => {
            let data: Vec<Value> = ms.iter().map(|m| model_json(&m.id, &m.display)).collect();
            Reply::json(200, &json!({ "data": data, "has_more": false, "first_id": ms.first().map(|m| &m.id), "last_id": ms.last().map(|m| &m.id) }))
        }
        Err(e) => provider_error(Proto::Claude, &e),
    }
}

async fn model(api: &Arc<Api>, id: &str) -> Reply {
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Claude, &e),
    };
    match client.resolve(id).await {
        Ok((m, _)) => Reply::json(200, &model_json(&m.id, &m.display)),
        Err(e) if e.kind == crate::providers::ErrorKind::BadRequest => error(Proto::Claude, 404, "not_found_error", &e.message),
        Err(e) => provider_error(Proto::Claude, &e),
    }
}

/// `system`: a string or text blocks.
fn system_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items.iter().filter_map(|i| i.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

fn parse_messages(msgs: &[Value]) -> Result<(Vec<Turn>, Vec<gw::InputFile>), String> {
    let mut turns = Vec::new();
    let mut files = Vec::new();
    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let mut parts = Vec::new();
        let mut attached = 0;
        match m.get("content").unwrap_or(&Value::Null) {
            Value::String(s) => parts.push(s.clone()),
            Value::Null => {}
            Value::Array(blocks) => {
                for (i, b) in blocks.iter().enumerate() {
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                                parts.push(t.to_string());
                            }
                        }
                        "image" | "document" => {
                            let src = b.get("source").unwrap_or(&Value::Null);
                            if src.get("type").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("base64")) {
                                let mime = src.get("media_type").and_then(Value::as_str).unwrap_or("application/octet-stream");
                                if let Some(data) = src.get("data").and_then(Value::as_str).and_then(c::decode_b64).filter(|d| !d.is_empty()) {
                                    let prefix = if b["type"] == "image" { "image" } else { "document" };
                                    files.push(c::input_file(prefix, i + 1, mime, data, b.get("title").and_then(Value::as_str)));
                                    attached += 1;
                                }
                            } else if src.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(t) = src.get("data").and_then(Value::as_str) {
                                    parts.push(t.to_string());
                                }
                            }
                        }
                        "tool_use" => parts.push(c::call_line(
                            b.get("name").and_then(Value::as_str).unwrap_or(""),
                            b.get("id").and_then(Value::as_str).unwrap_or(""),
                            &b.get("input").map(Value::to_string).unwrap_or_else(|| "{}".into()),
                        )),
                        "tool_result" => parts.push(c::result_line(b.get("tool_use_id").and_then(Value::as_str).unwrap_or(""), &result_text(b.get("content")))),
                        _ => {}
                    }
                }
            }
            other => return Err(format!("unsupported messages.content format: {other}")),
        }
        turns.push(Turn { role: c::role_of(role), text: parts.join("\n"), files: attached });
    }
    Ok((turns, files))
}

/// The bridge tools and whether a call is required (`tool_choice`).
fn tools_of(body: &Value) -> (Vec<Value>, bool) {
    let mut tools: Vec<Value> = body
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| Some(c::bridge_tool(t.get("name")?.as_str()?, t.get("description").and_then(Value::as_str).unwrap_or(""), t.get("input_schema"))))
        .collect();
    let choice = body.get("tool_choice");
    let kind = choice.and_then(|c| c.get("type")).and_then(Value::as_str).unwrap_or("auto");
    match kind {
        "none" => (Vec::new(), false),
        "tool" => {
            let name = choice.and_then(|c| c.get("name")).and_then(Value::as_str).unwrap_or("");
            tools.retain(|t| t["name"] == name);
            let must = !tools.is_empty();
            (tools, must)
        }
        "any" => {
            let must = !tools.is_empty();
            (tools, must)
        }
        _ => (tools, false),
    }
}

/// The prompt: the conversation, wrapped by the tool bridge when tools are on.
fn prompt_of(body: &Value) -> Result<(String, Vec<gw::InputFile>, Vec<Value>, bool), String> {
    let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let (turns, files) = parse_messages(&msgs)?;
    let conversation = c::build_prompt(&turns, &system_text(body.get("system")));
    let (tools, must) = tools_of(body);
    Ok((conversation, files, tools, must))
}

fn count_tokens(req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(_) => return bad("Invalid JSON body"),
    };
    match prompt_of(&body) {
        Ok((conversation, _, tools, _)) => {
            let prompt = if tools.is_empty() { conversation } else { gw::bridge_prompt(&tools, &conversation) };
            Reply::json(200, &json!({ "input_tokens": gw::estimate_tokens(&prompt) }))
        }
        Err(e) => bad(&e),
    }
}

struct Out {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// The open block: (kind, index).
    open: Option<(&'static str, usize)>,
    next: usize,
}

impl Out {
    fn event(&self, name: &str, data: Value) -> bool {
        self.tx.send(sse_event(Some(name), &data)).is_ok()
    }

    fn close(&mut self) -> bool {
        match self.open.take() {
            Some((_, i)) => self.event("content_block_stop", json!({ "type": "content_block_stop", "index": i })),
            None => true,
        }
    }

    /// Open a block of `kind` unless it is the open one.
    fn ensure(&mut self, kind: &'static str, block: Value) -> bool {
        if self.open.is_some_and(|(k, _)| k == kind) {
            return true;
        }
        if !self.close() {
            return false;
        }
        let i = self.next;
        self.next += 1;
        self.open = Some((kind, i));
        self.event("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": block }))
    }

    fn delta(&mut self, kind: &'static str, text: &str) -> bool {
        let (block, delta) = if kind == "thinking" {
            (json!({ "type": "thinking", "thinking": "", "signature": "" }), json!({ "type": "thinking_delta", "thinking": text }))
        } else {
            (json!({ "type": "text", "text": "" }), json!({ "type": "text_delta", "text": text }))
        };
        if !self.ensure(kind, block) {
            return false;
        }
        let i = self.open.map(|o| o.1).unwrap_or(0);
        self.event("content_block_delta", json!({ "type": "content_block_delta", "index": i, "delta": delta }))
    }

    async fn text(&mut self, kind: &'static str, text: &str) -> bool {
        for piece in c::split_chunks(text) {
            if !self.delta(kind, &piece) {
                return false;
            }
            c::pace().await;
        }
        true
    }
}

fn tool_use_json(tc: &crate::providers::ToolCall) -> Value {
    let input: Value = serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
    json!({ "type": "tool_use", "id": format!("toolu_{}", tc.id.trim_start_matches("call_")), "name": tc.name, "input": input })
}

async fn messages(api: &Arc<Api>, req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(_) => return bad("Invalid JSON body"),
    };
    let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    if msgs.is_empty() {
        return bad("messages array cannot be empty");
    }
    let (conversation, files, tools, must_call) = match prompt_of(&body) {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    if conversation.trim().is_empty() && files.is_empty() {
        return bad("all messages have empty content");
    }
    let requested = body.get("model").and_then(Value::as_str).unwrap_or("").to_string();
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return provider_error(Proto::Claude, &e),
    };
    let (m, _) = match client.resolve(&requested).await {
        Ok(v) => v,
        Err(e) if e.kind == crate::providers::ErrorKind::BadRequest => return bad(&e.message),
        Err(e) => return provider_error(Proto::Claude, &e),
    };
    let thinking = body.get("thinking").and_then(|t| t.get("type")).and_then(Value::as_str) == Some("enabled");
    let opts = gw::Options { model: requested.clone(), effort: thinking.then(|| "high".to_string()), files, ..Default::default() };
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let id = format!("msg_{}", uuid::Uuid::new_v4().simple());

    if !stream {
        let result = if tools.is_empty() {
            c::generate(&client, &conversation, &opts, None).await.map(|(g, _)| {
                let usage = c::usage(&conversation, &g.reply);
                (g, Vec::new(), String::new(), usage)
            })
        } else {
            c::generate_with_tools(&client, &conversation, &tools, must_call, &opts).await.map(|(g, calls, content, prompt)| {
                let usage = c::usage(&prompt, &g.reply);
                (g, calls, content, usage)
            })
        };
        let (g, calls, content, usage) = match result {
            Ok(v) => v,
            Err(e) => return error(Proto::Claude, super::provider_status(&e, Proto::Claude).0.max(500), "api_error", &e.message),
        };
        let text = if tools.is_empty() { c::with_images(&gw::clean_generated_text(&g.reply.text), &g.reply.images) } else { content };
        let mut blocks = Vec::new();
        if !g.reply.reasoning.is_empty() {
            blocks.push(json!({ "type": "thinking", "thinking": g.reply.reasoning, "signature": "" }));
        }
        if !text.is_empty() || calls.is_empty() {
            blocks.push(json!({ "type": "text", "text": text }));
        }
        blocks.extend(calls.iter().map(tool_use_json));
        let mut msg = json!({
            "id": id, "type": "message", "role": "assistant", "model": g.model, "content": blocks,
            "stop_reason": if calls.is_empty() { "end_turn" } else { "tool_use" }, "stop_sequence": null,
            "usage": { "input_tokens": usage.0, "output_tokens": usage.1 }
        });
        if !g.reply.canvases.is_empty() {
            msg["canvases"] = Value::Array(g.reply.canvases.iter().map(gw::Canvas::file_json).collect());
        }
        return Reply::json(200, &msg);
    }

    let (reply, tx) = c::pipe("text/event-stream");
    let model_name = m.id.clone();
    tokio::spawn(async move {
        let mut out = Out { tx, open: None, next: 0 };
        let start = json!({ "type": "message_start", "message": {
            "id": id, "type": "message", "role": "assistant", "model": model_name, "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": { "input_tokens": gw::estimate_tokens(&conversation), "output_tokens": 1 } } });
        if !out.event("message_start", start) || !out.event("ping", json!({ "type": "ping" })) {
            return;
        }
        let fail = |out: &Out, e: &str| {
            out.event("error", json!({ "type": "error", "error": { "type": "api_error", "message": e } }));
        };
        let (stop, usage) = if tools.is_empty() {
            let mut thought = false;
            let result = {
                let mut emit = |ev: Ev| match ev {
                    Ev::Reasoning(r) => {
                        thought = true;
                        out.delta("thinking", &r)
                    }
                    Ev::Text(t) => out.delta("text", &t),
                };
                c::generate(&client, &conversation, &opts, Some(&mut emit)).await
            };
            let (g, sent) = match result {
                Ok(v) => v,
                Err(e) => return fail(&out, &e.message),
            };
            if !thought && !g.reply.reasoning.is_empty() && sent.is_empty() && !out.text("thinking", &g.reply.reasoning).await {
                return;
            }
            let full = c::with_images(&gw::clean_generated_text(&g.reply.text), &g.reply.images);
            let rest = c::remainder(&sent, &full);
            if (!rest.is_empty() || out.next == 0) && !out.ensure("text", json!({ "type": "text", "text": "" })) {
                return;
            }
            if !out.text("text", &rest).await {
                return;
            }
            ("end_turn", c::usage(&conversation, &g.reply))
        } else {
            let (g, calls, content, prompt) = match c::generate_with_tools(&client, &conversation, &tools, must_call, &opts).await {
                Ok(v) => v,
                Err(e) => return fail(&out, &e.message),
            };
            if !g.reply.reasoning.is_empty() && !out.text("thinking", &g.reply.reasoning).await {
                return;
            }
            if !content.is_empty() && !out.text("text", &content).await {
                return;
            }
            for tc in &calls {
                let block = tool_use_json(tc);
                let input = block["input"].to_string();
                let mut start = block.clone();
                start["input"] = json!({});
                if !out.close() {
                    return;
                }
                let i = out.next;
                out.next += 1;
                out.event("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": start }));
                out.event("content_block_delta", json!({ "type": "content_block_delta", "index": i, "delta": { "type": "input_json_delta", "partial_json": input } }));
                out.event("content_block_stop", json!({ "type": "content_block_stop", "index": i }));
            }
            if calls.is_empty() && out.next == 0 {
                out.ensure("text", json!({ "type": "text", "text": "" }));
            }
            (if calls.is_empty() { "end_turn" } else { "tool_use" }, c::usage(&prompt, &g.reply))
        };
        out.close();
        out.event("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": { "input_tokens": usage.0, "output_tokens": usage.1 } }));
        out.event("message_stop", json!({ "type": "message_stop" }));
    });
    reply
}
