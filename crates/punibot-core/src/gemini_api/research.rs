//! Deep research, as gemini-web-to-api does it: ordinary Gemini Web calls
//! in a loop — a plan of sub-questions, one researched answer per question
//! (with sources), then a written report. Plus the "interactions" API: the
//! same research run in the background and polled.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::common as c;
use super::http::{sse_event, Reply, Request};
use super::{error, Api, Proto};
use crate::gemini_web as gw;

fn bad(msg: &str) -> Reply {
    error(Proto::Gemini, 400, "invalid_request_error", msg)
}

struct Req {
    query: String,
    model: String,
    language: String,
    max_sources: usize,
    images: Vec<gw::InputFile>,
}

fn parse(body: &Value, key: &str) -> Result<Req, String> {
    let query = body.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    if query.is_empty() {
        return Err(format!("{key} field is required"));
    }
    let mut images = Vec::new();
    for (i, img) in body.get("images").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let mime = img.get("mime_type").and_then(Value::as_str).unwrap_or("image/png");
        if let Some(data) = img.get("data").and_then(Value::as_str).and_then(c::decode_b64).filter(|d| !d.is_empty()) {
            images.push(c::input_file("image", i + 1, mime, data, img.get("name").and_then(Value::as_str)));
        }
    }
    Ok(Req {
        query,
        model: body.get("model").and_then(Value::as_str).unwrap_or("").to_string(),
        language: body.get("language").and_then(Value::as_str).map(str::trim).filter(|l| !l.is_empty()).unwrap_or("English").to_string(),
        max_sources: body.get("max_sources").and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(10) as usize,
        images,
    })
}

fn q(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// Text from one plain generation.
async fn ask(client: &gw::Client, prompt: &str, model: &str, files: Vec<gw::InputFile>) -> Result<String, String> {
    let (_keep, mut cancel) = watch::channel(false);
    let opts = gw::Options { model: model.to_string(), files, ..Default::default() };
    client.generate(prompt, &opts, None, &mut cancel).await.map(|g| g.reply.text).map_err(|e| e.message)
}

/// The first JSON object in a reply, fences and chatter around it ignored.
fn json_in(text: &str) -> Option<Value> {
    c::extract_json(text).filter(Value::is_object)
}

fn step(n: usize, kind: &str, description: String, query: Option<&str>, result: Option<String>) -> Value {
    let mut s = json!({ "step_number": n, "type": kind, "description": description });
    if let Some(q) = query {
        s["query"] = json!(q);
    }
    if let Some(r) = result {
        s["result"] = json!(r);
    }
    s
}

type Emit = mpsc::UnboundedSender<Value>;

fn event(tx: Option<&Emit>, v: Value) -> bool {
    tx.is_none_or(|t| t.send(v).is_ok())
}

/// The whole research. With `tx`, progress events go out as it runs.
async fn research(client: &gw::Client, r: Req, tx: Option<Emit>) -> Result<Value, String> {
    let started = Instant::now();
    let created = c::now();
    let tx = tx.as_ref();
    let mut steps = Vec::new();
    let mut query = r.query.clone();
    let mut n = 0;

    if !r.images.is_empty() {
        event(tx, json!({ "event": "progress", "message": "Analyzing attached image context...", "progress": 3 }));
        let prompt = format!(
            "Analyze the attached image(s) as research context for the following topic.\n\nRESEARCH TOPIC: {}\n\nReturn a detailed textual description in {} that captures:\n- visible objects, text, people, UI elements, charts, diagrams, or documents\n- any facts or clues relevant to the research topic\n- uncertainties or details that need external verification\n\nThis description will be used as context for a deep research workflow.",
            q(&r.query),
            r.language
        );
        let desc = ask(client, &prompt, &r.model, r.images.clone()).await.map_err(|e| format!("image analysis failed: {e}"))?;
        let desc = desc.trim();
        if !desc.is_empty() {
            query = format!("{}\n\nAttached image context:\n{desc}", r.query);
        }
        n += 1;
        let s = step(n, "image_analysis", format!("Analyzed {} attached image(s) as research context", r.images.len()), Some(&r.query), Some(format!("Image context: {} chars", desc.len())));
        event(tx, json!({ "event": "step", "step": s, "progress": 5 }));
        steps.push(s);
    }

    event(tx, json!({ "event": "progress", "message": "Planning research strategy...", "progress": 5 }));
    let plan_prompt = format!(
        "You are a deep research planner. Given a research topic, produce a structured JSON research plan.\n\nRESEARCH TOPIC: {}\n\nOUTPUT: valid JSON only (no markdown fences), with this exact structure:\n{{\n  \"sub_questions\": [\n    \"Specific question 1 to investigate\",\n    \"Specific question 2 to investigate\",\n    \"Specific question 3 to investigate\",\n    \"Specific question 4 to investigate\",\n    \"Specific question 5 to investigate\"\n  ],\n  \"outline\": [\n    \"Section 1 title\",\n    \"Section 2 title\",\n    \"Section 3 title\",\n    \"Section 4 title\"\n  ]\n}}\n\nGenerate 4-6 targeted sub-questions that together provide comprehensive coverage.\nAnswer in {}.",
        q(&query),
        r.language
    );
    let plan = ask(client, &plan_prompt, &r.model, Vec::new()).await.map_err(|e| format!("planning failed: {e}"))?;
    let strings = |v: Option<&Value>| v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
    let (subs, outline) = match json_in(&plan) {
        Some(p) => (strings(p.get("sub_questions")), strings(p.get("outline"))),
        None => {
            let lines: Vec<String> = plan.trim().lines().map(|l| l.trim_start_matches(|c: char| "-*0123456789. ".contains(c)).trim().to_string()).filter(|l| !l.is_empty()).collect();
            (if lines.is_empty() { vec![query.clone()] } else { lines }, Vec::new())
        }
    };
    n += 1;
    let s = step(n, "plan", format!("Generated research plan with {} sub-questions", subs.len()), None, Some(subs.join(" | ")));
    event(tx, json!({ "event": "step", "step": s, "progress": 10 }));
    steps.push(s);

    let mut findings: Vec<(String, String)> = Vec::new();
    let mut sources: Vec<Value> = Vec::new();
    let total = subs.len().max(1);
    for (i, sq) in subs.iter().enumerate() {
        let pct = 10 + (i as f64 / total as f64 * 70.0) as i64;
        if !event(tx, json!({ "event": "progress", "message": format!("Researching [{}/{}]: {sq}", i + 1, subs.len()), "progress": pct })) {
            return Err("client disconnected".into());
        }
        let prompt = format!(
            "You are a research specialist. Thoroughly research the following question and provide a detailed, factual answer with cited sources.\n\nQUESTION: {}\n\nRespond with valid JSON only (no markdown fences):\n{{\n  \"answer\": \"Comprehensive, detailed answer in {} (minimum 300 words). Use facts and specific data.\",\n  \"sources\": [\n    {{\"title\": \"Source title\", \"url\": \"https://example.com/page\", \"snippet\": \"Relevant excerpt\", \"domain\": \"example.com\"}},\n    {{\"title\": \"Source title 2\", \"url\": \"https://example2.com/page\", \"snippet\": \"Relevant excerpt\", \"domain\": \"example2.com\"}}\n  ]\n}}\n\nProvide 2-4 realistic sources that would typically be consulted for this topic.",
            q(sq),
            r.language
        );
        n += 1;
        let text = match ask(client, &prompt, &r.model, Vec::new()).await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("deep research: sub-question failed: {e}");
                continue;
            }
        };
        let (answer, found) = match json_in(&text) {
            Some(p) => (p.get("answer").and_then(Value::as_str).unwrap_or("").to_string(), p.get("sources").and_then(Value::as_array).cloned().unwrap_or_default()),
            None => (text.clone(), Vec::new()),
        };
        let mut new_sources = Vec::new();
        for mut src in found.into_iter().filter(Value::is_object) {
            if src.get("domain").and_then(Value::as_str).unwrap_or("").is_empty() {
                if let Some(host) = src.get("url").and_then(Value::as_str).and_then(|u| reqwest::Url::parse(u).ok()).and_then(|u| u.host_str().map(str::to_string)) {
                    src["domain"] = json!(host);
                }
            }
            new_sources.push(src);
        }
        let s = step(n, "search", format!("Researched: {sq}"), Some(sq), Some(format!("Found {} sources, {} chars", new_sources.len(), answer.len())));
        event(tx, json!({ "event": "step", "step": s, "progress": pct + 5 }));
        steps.push(s);
        for src in &new_sources {
            event(tx, json!({ "event": "source", "message": src.get("title").and_then(Value::as_str).unwrap_or(""), "source": src, "progress": pct + 5 }));
        }
        sources.extend(new_sources);
        findings.push((sq.clone(), answer));
    }
    if findings.is_empty() {
        return Err("all sub-question research failed".into());
    }

    event(tx, json!({ "event": "progress", "message": "Synthesizing findings into final report...", "progress": 85 }));
    let mut body = format!("RESEARCH TOPIC: {}\n\nREPORT OUTLINE: {}\n\nRESEARCH FINDINGS:\n", q(&query), outline.join(" | "));
    for (i, (question, answer)) in findings.iter().enumerate() {
        body.push_str(&format!("\n### Finding {}: {}\n{}\n", i + 1, q(question), q(answer)));
    }
    let prompt = format!(
        "You are a research writer. Using the research findings below, write a comprehensive, well-structured research report.\n\n{body}\n\nWrite the final report in {}. Requirements:\n- Use markdown with clear headings (##, ###)\n- Minimum 800 words\n- Include an Executive Summary\n- Cover all findings in the outline structure\n- End with a clear Conclusion and Recommendations\n- Cite specific facts and data points from the findings\n\nOutput the report text directly (no JSON wrapper).",
        r.language
    );
    let summary = ask(client, &prompt, &r.model, Vec::new()).await.map_err(|e| format!("synthesis failed: {e}"))?;
    n += 1;
    let s = step(n, "synthesize", "Synthesized all findings into comprehensive report".into(), None, Some(format!("Report: {} chars", summary.len())));
    event(tx, json!({ "event": "step", "step": s, "progress": 95 }));
    steps.push(s);

    let mut seen = std::collections::HashSet::new();
    sources.retain(|s| {
        let key = s.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()).or_else(|| s.get("title").and_then(Value::as_str)).unwrap_or("").to_string();
        seen.insert(key)
    });
    sources.truncate(r.max_sources);
    let head: String = r.query.chars().take(8).filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
    Ok(json!({
        "id": format!("research-{head}-{created:x}"),
        "status": "completed",
        "query": r.query,
        "summary": summary,
        "sources": sources,
        "steps": steps,
        "model": r.model,
        "created_at": created,
        "completed_at": c::now(),
        "duration_ms": started.elapsed().as_millis() as u64,
    }))
}

/// `POST /deepresearch` (whole result) and `/deepresearch/stream` (SSE events).
pub async fn run(api: &Arc<Api>, req: &Request, stream: bool) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let r = match parse(&body, "query") {
        Ok(r) => r,
        Err(e) => return bad(&e),
    };
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return super::provider_error(Proto::Gemini, &e),
    };
    if !stream {
        return match research(&client, r, None).await {
            Ok(v) => Reply::json(200, &v),
            Err(e) => error(Proto::Gemini, 500, "api_error", &e),
        };
    }
    let (reply, out) = c::pipe("text/event-stream");
    tokio::spawn(async move {
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let task = tokio::spawn(async move { research(&client, r, Some(tx)).await });
        while let Some(ev) = rx.recv().await {
            if out.send(sse_event(None, &ev)).is_err() {
                return;
            }
        }
        match task.await {
            Ok(Ok(result)) => {
                let _ = out.send(sse_event(None, &json!({ "event": "result", "message": "Research complete", "result": result, "progress": 100 })));
                let _ = out.send(sse_event(None, &json!({ "event": "done", "message": "done", "progress": 100 })));
            }
            Ok(Err(e)) => {
                let _ = out.send(sse_event(None, &json!({ "event": "error", "error": e })));
            }
            Err(e) => {
                let _ = out.send(sse_event(None, &json!({ "event": "error", "error": e.to_string() })));
            }
        }
    });
    reply
}

// ------------------------------------------------------------------ interactions

struct Task {
    value: Value,
    made: Instant,
}

static TASKS: LazyLock<Mutex<HashMap<String, Task>>> = LazyLock::new(Default::default);

fn prune(map: &mut HashMap<String, Task>) {
    map.retain(|_, t| t.made.elapsed().as_secs() < 24 * 3600);
}

fn interaction_of(result: &Value) -> Value {
    json!({
        "id": result["id"], "status": "completed", "query": result["query"],
        "outputs": [{ "text": result["summary"] }],
        "sources": result["sources"], "steps": result["steps"],
        "created_at": result["created_at"], "completed_at": result["completed_at"], "duration_ms": result["duration_ms"],
    })
}

/// `POST /interactions`: start (202 + poll) or stream a research task.
pub async fn interaction_create(api: &Arc<Api>, req: &Request) -> Reply {
    let body = match req.json() {
        Ok(v) => v,
        Err(e) => return bad(&e),
    };
    let r = match parse(&body, "input") {
        Ok(r) => r,
        Err(e) => return bad(&e),
    };
    let client = match api.client().await {
        Ok(c) => c,
        Err(e) => return super::provider_error(Proto::Gemini, &e),
    };
    let query = r.query.clone();
    if body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        let (reply, out) = c::pipe("text/event-stream");
        tokio::spawn(async move {
            let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
            let task = tokio::spawn(async move { research(&client, r, Some(tx)).await });
            while let Some(ev) = rx.recv().await {
                if ev["event"] == "source" {
                    continue;
                }
                if out.send(sse_event(None, &json!({ "id": "", "status": "in_progress", "query": query, "created_at": 0 }))).is_err() {
                    return;
                }
            }
            let last = match task.await {
                Ok(Ok(result)) => interaction_of(&result),
                Ok(Err(e)) => json!({ "id": "", "status": "failed", "query": query, "error": e, "created_at": 0 }),
                Err(e) => json!({ "id": "", "status": "failed", "query": query, "error": e.to_string(), "created_at": 0 }),
            };
            let _ = out.send(sse_event(None, &last));
        });
        return reply;
    }
    let mut id = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut id);
    let id = format!("task-{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let start = json!({ "id": id, "status": "in_progress", "query": query, "created_at": c::now() });
    {
        let mut map = TASKS.lock().unwrap();
        prune(&mut map);
        map.insert(id.clone(), Task { value: start.clone(), made: Instant::now() });
    }
    let task_id = id.clone();
    tokio::spawn(async move {
        let result = tokio::time::timeout(std::time::Duration::from_secs(30 * 60), research(&client, r, None)).await;
        let mut map = TASKS.lock().unwrap();
        let Some(t) = map.get_mut(&task_id) else { return };
        let created = t.value["created_at"].clone();
        t.value = match result {
            Ok(Ok(res)) => {
                let mut v = interaction_of(&res);
                v["id"] = json!(task_id);
                v["created_at"] = created;
                v
            }
            Ok(Err(e)) => json!({ "id": task_id, "status": "failed", "query": query, "error": e, "created_at": created }),
            Err(_) => json!({ "id": task_id, "status": "failed", "query": query, "error": "research timed out", "created_at": created }),
        };
    });
    Reply::json(202, &start)
}

pub fn interaction_get(id: &str) -> Reply {
    let mut map = TASKS.lock().unwrap();
    prune(&mut map);
    match map.get(id) {
        Some(t) => Reply::json(200, &t.value),
        None => Reply::json(404, &json!({ "error": { "message": format!("task \"{id}\" not found"), "type": "not_found" } })),
    }
}
