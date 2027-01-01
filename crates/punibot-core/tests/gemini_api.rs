//! The local Gemini Web API server against a fake Gemini web app: OpenAI,
//! Claude and Gemini protocols (whole and streamed), tools, images, canvas,
//! deep research, video jobs, the admin cookie push and the API key.

use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
struct Fake {
    answers: VecDeque<String>,
    conversations: VecDeque<String>,
    seen: Vec<(String, String)>,
}

type Shared = Arc<Mutex<Fake>>;

fn models_body() -> String {
    let mut status = vec![Value::Null; 18];
    status[14] = json!(1000);
    let mut flash = vec![Value::Null; 20];
    flash[0] = json!("flash-id");
    flash[1] = json!("Fast");
    flash[11] = json!("Gemini 3 Flash");
    flash[17] = json!(1);
    status[15] = json!([flash]);
    status[16] = json!([8]);
    let record = json!([["wrb.fr", "otAQ7b", Value::Array(status).to_string(), null, null, null, "generic"]]).to_string();
    format!(")]}}'\n\n{}\n{record}\n", record.len())
}

fn cand_frame(cid: &str, cand: Value) -> String {
    let payload = json!([null, [cid, "r_1"], null, null, [cand]]).to_string();
    json!([["wrb.fr", null, payload]]).to_string()
}

fn text_frame(text: &str) -> String {
    cand_frame("c_1", json!(["rc_1", [text]]))
}

fn stream_body(frames: &[String]) -> String {
    let mut s = String::from(")]}'\n\n");
    for f in frames {
        s.push_str(&format!("{}\n{f}\n", f.len()));
    }
    s.push_str("[[\"e\",4,null,null,123]]\n");
    s
}

fn answer(text: &str) -> String {
    stream_body(&[text_frame(text)])
}

/// ftyp + moov/mvhd (8 s).
fn mp4() -> Vec<u8> {
    let mut mvhd = vec![0u8; 20];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd[16..20].copy_from_slice(&8000u32.to_be_bytes());
    let mut mv = ((mvhd.len() + 8) as u32).to_be_bytes().to_vec();
    mv.extend_from_slice(b"mvhd");
    mv.extend_from_slice(&mvhd);
    let mut data = 16u32.to_be_bytes().to_vec();
    data.extend_from_slice(b"ftypisom\0\0\0\0");
    data.extend_from_slice(&((mv.len() + 8) as u32).to_be_bytes());
    data.extend_from_slice(b"moov");
    data.extend_from_slice(&mv);
    data
}

async fn fake_gemini(shared: Shared) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let shared = shared.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head, body) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_string();
                        let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        while buf.len() < i + 4 + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        break (head, String::from_utf8_lossy(&buf[i + 4..]).to_string());
                    }
                };
                let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                let path = target.split('?').next().unwrap_or("").to_string();
                let (ctype, out): (&str, Vec<u8>) = {
                    let mut f = shared.lock().unwrap();
                    f.seen.push((target.clone(), body));
                    if path.ends_with("/app") {
                        ("text/html", br#"<script>WIZ_global_data = {"SNlM0e":"TOKEN_1","cfb2h":"boq_bl","FdrFJe":"sid_9","TuX5cc":"en","qKIAYe":"feeds/x"};</script>"#.to_vec())
                    } else if path.contains("batchexecute") && target.contains("rpcids=hNvQHb") {
                        ("text/plain", f.conversations.pop_front().unwrap_or_default().into_bytes())
                    } else if path.contains("batchexecute") {
                        ("text/plain", models_body().into_bytes())
                    } else if path.contains("StreamGenerate") {
                        ("text/plain", f.answers.pop_front().unwrap_or_default().into_bytes())
                    } else if path.starts_with("/media/cat.png") {
                        ("image/png", b"PNGDATA".to_vec())
                    } else if path.starts_with("/media/v.mp4") {
                        ("video/mp4", mp4())
                    } else {
                        ("text/plain", Vec::new())
                    }
                };
                let mut resp = format!("HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", out.len()).into_bytes();
                resp.extend_from_slice(&out);
                let _ = sock.write_all(&resp).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

fn sse_data(body: &str) -> Vec<Value> {
    body.lines().filter_map(|l| l.strip_prefix("data: ")).filter(|d| *d != "[DONE]").filter_map(|d| serde_json::from_str(d).ok()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gemini_api_speaks_openai_claude_and_gemini() {
    let home = std::env::temp_dir().join(format!("punibot-gapi-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&home).unwrap();
    std::env::set_var("PUNIBOT_HOME", &home);

    let shared: Shared = Arc::new(Mutex::new(Fake::default()));
    let base = fake_gemini(shared.clone()).await;
    let mut cfg = Config::default();
    cfg.providers.insert("gemini_web".into(), ProviderConfig { api_key: Some("__Secure-1PSID=psid; __Secure-1PSIDTS=ts".into()), api_base: Some(base.clone()), ..Default::default() });
    cfg.extra.insert("geminiApi".into(), json!({ "enabled": true, "host": "127.0.0.1", "port": 0, "apiKey": "k1", "adminKey": "adm" }));
    let db = DbStore::open(&home.join("s.sqlite3")).unwrap();
    let state = AppState::new(cfg, db);
    punibot_core::gemini_api::sync(&state).await;
    let status = punibot_core::gemini_api::status();
    let addr = status.running.clone().unwrap_or_else(|| panic!("server did not start: {status:?}"));
    let api = format!("http://{addr}");
    let http = reqwest::Client::new();
    let push = |a: &[String]| shared.lock().unwrap().answers.extend(a.iter().cloned());

    // The API key guards every protocol route.
    let r = http.get(format!("{api}/v1/models")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let auth = |b: reqwest::RequestBuilder| b.bearer_auth("k1");

    // OpenAI models, with the tool variants.
    let v: Value = auth(http.get(format!("{api}/v1/models"))).send().await.unwrap().json().await.unwrap();
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"gemini-3-flash") && ids.contains(&"gemini-3-flash-canvas"), "{ids:?}");

    // 1. Chat completion, whole.
    push(&[answer("Hello from Gemini")]);
    let v: Value = auth(http.post(format!("{api}/v1/chat/completions")))
        .json(&json!({ "model": "gemini-3-flash", "messages": [{ "role": "system", "content": "Be brief." }, { "role": "user", "content": "hi" }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from Gemini", "{v}");
    assert!(v["usage"]["total_tokens"].as_i64().unwrap() > 0);
    {
        let f = shared.lock().unwrap();
        let gen = f.seen.iter().rev().find(|(t, _)| t.contains("StreamGenerate")).unwrap();
        let body = urlencoding::decode(&gen.1.replace('+', " ")).unwrap().into_owned();
        assert!(body.contains("System: Be brief.") && body.contains("User: hi"), "{body}");
    }

    // 2. Chat completion, streamed live.
    push(&[stream_body(&[text_frame("Hi there"), text_frame("Hi there friend")])]);
    let body = auth(http.post(format!("{api}/v1/chat/completions"))).json(&json!({ "messages": [{ "role": "user", "content": "hi" }], "stream": true, "stream_options": { "include_usage": true } })).send().await.unwrap().text().await.unwrap();
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    let chunks = sse_data(&body);
    let text: String = chunks.iter().filter_map(|c| c["choices"][0]["delta"]["content"].as_str()).collect();
    assert_eq!(text, "Hi there friend");
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
    assert!(chunks.iter().any(|c| c["choices"][0]["finish_reason"] == "stop"));
    assert!(chunks.last().unwrap()["usage"]["total_tokens"].as_i64().unwrap() > 0);

    // A file whose kind is written in letters of another length than their small ones: left out, and the server goes on.
    for kind in ["\u{212a}".to_string(), "\u{130}".repeat(20)] {
        push(&[answer("Still here")]);
        let said = json!([{ "type": "text", "text": "hi" }, { "type": "image_url", "image_url": { "url": format!("data:{kind};base64,?") } }]);
        let v: Value = auth(http.post(format!("{api}/v1/chat/completions"))).json(&json!({ "messages": [{ "role": "user", "content": said }] })).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "Still here", "{v}");
    }

    // 3. Tools through the bridge.
    push(&[answer("```json\n{\"tool_calls\":[{\"name\":\"get_weather\",\"arguments\":{\"city\":\"Hanoi\"}}]}\n```")]);
    let tools = json!([{ "type": "function", "function": { "name": "get_weather", "parameters": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] } } }]);
    let v: Value = auth(http.post(format!("{api}/openai/v1/chat/completions"))).json(&json!({ "messages": [{ "role": "user", "content": "weather?" }], "tools": tools })).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls", "{v}");
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], "{\"city\":\"Hanoi\"}");

    // 4. JSON mode with a schema (a fence around it is fine).
    push(&[answer("```json\n{\"name\": \"Mai\", \"age\": 3}\n```")]);
    let v: Value = auth(http.post(format!("{api}/v1/chat/completions")))
        .json(&json!({ "messages": [{ "role": "user", "content": "a cat" }], "response_format": { "type": "json_schema", "json_schema": { "name": "cat", "schema": { "type": "object", "required": ["name"] } } } }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let content: Value = serde_json::from_str(v["choices"][0]["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["name"], "Mai");

    // 5. Claude messages, whole and streamed.
    push(&[answer("Xin chào")]);
    let v: Value = auth(http.post(format!("{api}/v1/messages")))
        .header("anthropic-version", "2023-06-01")
        .json(&json!({ "model": "gemini-3-flash", "max_tokens": 100, "system": "Be kind.", "messages": [{ "role": "user", "content": [{ "type": "text", "text": "chào" }] }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["type"], "message");
    assert_eq!(v["content"][0]["text"], "Xin chào", "{v}");
    assert_eq!(v["stop_reason"], "end_turn");
    push(&[stream_body(&[text_frame("One two"), text_frame("One two three")])]);
    let body = auth(http.post(format!("{api}/claude/v1/messages"))).json(&json!({ "max_tokens": 10, "stream": true, "messages": [{ "role": "user", "content": "count" }] })).send().await.unwrap().text().await.unwrap();
    let events: Vec<&str> = body.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
    assert_eq!(events.first(), Some(&"message_start"));
    assert_eq!(events.last(), Some(&"message_stop"));
    let text: String = sse_data(&body).iter().filter_map(|e| e["delta"]["text"].as_str()).collect();
    assert_eq!(text, "One two three");
    // Claude tool use.
    push(&[answer("{\"tool_calls\":[{\"name\":\"lookup\",\"arguments\":{\"q\":\"x\"}}]}")]);
    let v: Value = auth(http.post(format!("{api}/v1/messages")))
        .json(&json!({ "max_tokens": 10, "tools": [{ "name": "lookup", "input_schema": { "type": "object" } }], "messages": [{ "role": "user", "content": "find x" }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["stop_reason"], "tool_use", "{v}");
    let tool_use = v["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_use").unwrap();
    assert_eq!(tool_use["input"]["q"], "x");

    // 6. Gemini generateContent and its SSE stream.
    push(&[answer("Gemini says hi")]);
    let v: Value = auth(http.post(format!("{api}/v1beta/models/gemini-3-flash:generateContent")))
        .json(&json!({ "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["candidates"][0]["content"]["parts"][0]["text"], "Gemini says hi", "{v}");
    push(&[stream_body(&[text_frame("Alpha"), text_frame("Alpha beta")])]);
    let body = http.post(format!("{api}/gemini/v1beta/models/gemini-3-flash:streamGenerateContent?alt=sse&key=k1")).json(&json!({ "contents": [{ "parts": [{ "text": "go" }] }] })).send().await.unwrap().text().await.unwrap();
    let frames = sse_data(&body);
    let text: String = frames.iter().flat_map(|f| f["candidates"][0]["content"]["parts"].as_array().cloned().unwrap_or_default()).filter_map(|p| p["text"].as_str().map(str::to_string)).collect();
    assert_eq!(text, "Alpha beta");
    assert_eq!(frames.last().unwrap()["candidates"][0]["finishReason"], "STOP");
    // Function calling.
    push(&[answer("{\"tool_calls\":[{\"name\":\"add\",\"arguments\":{\"a\":1}}]}")]);
    let v: Value = auth(http.post(format!("{api}/v1beta/models/gemini-3-flash:generateContent")))
        .json(&json!({ "contents": [{ "parts": [{ "text": "add" }] }], "tools": [{ "functionDeclarations": [{ "name": "add", "parameters": { "type": "object" } }] }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["candidates"][0]["content"]["parts"][0]["functionCall"]["args"]["a"], 1, "{v}");

    // 7. Image generation, downloaded as base64.
    let meta = json!([null, 1, "cat.png", format!("{base}/media/cat.png"), null, "image/png", [64, 64]]);
    let mut cand = vec![Value::Null; 13];
    cand[0] = json!("rc_img");
    cand[1] = json!(["http://googleusercontent.com/image_generation_content/0"]);
    let mut media = vec![Value::Null; 8];
    media[7] = json!([[[[null, null, null, meta]]]]);
    cand[12] = Value::Array(media);
    push(&[stream_body(&[cand_frame("c_img", Value::Array(cand))])]);
    let v: Value = auth(http.post(format!("{api}/v1/images/generations"))).json(&json!({ "prompt": "a cat", "response_format": "b64_json" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["data"][0]["b64_json"], "UE5HREFUQQ==", "{v}");
    assert_eq!(v["data"][0]["revised_prompt"], "a cat");

    // 8. Canvas: the document comes back as a file and inline.
    let entry = json!(["c_x_index.html", null, "Todo", null, "```html\n<p>Todo</p>\n```", null, null, null, null, "index.html", 2, null, null, null, ["```html\n<p>Todo</p>\n```", "html"]]);
    let mut cand = vec![Value::Null; 31];
    cand[0] = json!("rc_c");
    cand[1] = json!(["Here: http://googleusercontent.com/immersive_entry_chip/0"]);
    cand[30] = json!([entry]);
    push(&[stream_body(&[cand_frame("c_cv", Value::Array(cand))])]);
    let v: Value = auth(http.post(format!("{api}/v1/chat/completions"))).json(&json!({ "model": "gemini-3-flash-canvas", "messages": [{ "role": "user", "content": "todo app" }] })).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["model"], "gemini-3-flash-canvas");
    assert_eq!(v["choices"][0]["message"]["canvases"][0]["content"], "<p>Todo</p>", "{v}");
    assert_eq!(v["choices"][0]["message"]["canvases"][0]["mime_type"], "text/html");
    assert!(v["choices"][0]["message"]["content"].as_str().unwrap().contains("```html"));
    {
        let f = shared.lock().unwrap();
        let gen = f.seen.iter().rev().find(|(t, _)| t.contains("StreamGenerate")).unwrap();
        let body = urlencoding::decode(&gen.1.replace('+', " ")).unwrap().into_owned();
        let freq: Value = serde_json::from_str(body.split("f.req=").nth(1).unwrap().split('&').next().unwrap()).unwrap();
        let inner: Value = serde_json::from_str(freq[1].as_str().unwrap()).unwrap();
        assert_eq!((inner[49].clone(), inner.as_array().unwrap().len()), (json!(2), 99), "canvas tool fields");
    }

    // 9. Deep research: plan, two findings, report.
    push(&[
        answer("{\"sub_questions\":[\"Q1?\",\"Q2?\"],\"outline\":[\"Intro\"]}"),
        answer("{\"answer\":\"A1\",\"sources\":[{\"title\":\"S1\",\"url\":\"https://a.example/1\"}]}"),
        answer("{\"answer\":\"A2\",\"sources\":[{\"title\":\"S1 again\",\"url\":\"https://a.example/1\"}]}"),
        answer("## Report\nAll good."),
    ]);
    let v: Value = auth(http.post(format!("{api}/gemini/v1beta/deepresearch"))).json(&json!({ "query": "cats" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["summary"], "## Report\nAll good.", "{v}");
    assert_eq!(v["sources"].as_array().unwrap().len(), 1);
    assert_eq!(v["sources"][0]["domain"], "a.example");
    assert_eq!(v["steps"].as_array().unwrap().len(), 4);

    // 10. Admin: the cookie status and a push (saved as the provider key).
    let r = http.get(format!("{api}/admin/cookies")).bearer_auth("wrong").send().await.unwrap();
    assert_eq!(r.status(), 401);
    let v: Value = http.get(format!("{api}/admin/cookies")).bearer_auth("adm").send().await.unwrap().json().await.unwrap();
    assert_eq!(v["psid_fingerprint"].as_str().unwrap().len(), 12, "{v}");
    let r = http.post(format!("{api}/admin/cookies")).bearer_auth("adm").json(&json!({ "cookies": "__Secure-1PSID=psid" })).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let v: Value = http.post(format!("{api}/admin/cookies")).bearer_auth("adm").json(&json!({ "cookies": "__Secure-1PSID=psid2; __Secure-1PSIDTS=ts2" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["status"], "updated", "{v}");
    assert_eq!(v["source"], "admin-api");
    let saved = std::fs::read_to_string(home.join("config.json")).unwrap();
    assert!(saved.contains("psid2"), "the pushed cookie is the provider key now");

    // 11. A video job: started, polled through the conversation, downloaded.
    push(&[answer("I'm generating your video. Check back in a few minutes.")]);
    let video = json!([null, 2, "video.mp4", null, null, "$t", null, [format!("{base}/media/thumb.png"), format!("{base}/media/v.mp4")], 2, null, null, "video/mp4", null, null, null, null, null, [[8, 0], 1280, 720], null, 1234]);
    let conv_cand = json!(["rc_v", ["Your video is ready!"], null, null, null, null, null, null, null, null, null, null, [{ "60": [[[[video]]]] }]]);
    let payload = json!([[[["c_1", "r_1"], null, [["a cat"], 2], [[conv_cand]]]]]).to_string();
    let conv = format!(")]}}'\n\n123\n{}\n", json!([["wrb.fr", "hNvQHb", payload, null, null, null, "generic"]]));
    shared.lock().unwrap().conversations.push_back(conv);
    let v: Value = auth(http.post(format!("{api}/v1/videos"))).json(&json!({ "prompt": "a cat", "size": "1280x720" })).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["status"], "in_progress", "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let r = auth(http.post(format!("{api}/v1/videos"))).json(&json!({ "prompt": "another" })).send().await.unwrap();
    assert_eq!(r.status(), 429, "one video at a time");
    // The same as a form of OkHttp, which writes one more line for each part.
    let form = "--xyz\r\nContent-Disposition: form-data; name=\"prompt\"\r\nContent-Length: 7\r\n\r\nanother\r\n--xyz--\r\n";
    let r = auth(http.post(format!("{api}/v1/videos"))).header("Content-Type", "multipart/form-data; boundary=xyz").body(form).send().await.unwrap();
    assert_eq!(r.status(), 429, "its prompt was read");
    let mut done = Value::Null;
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let v: Value = auth(http.get(format!("{api}/v1/videos/{id}"))).send().await.unwrap().json().await.unwrap();
        if v["status"] != "in_progress" {
            done = v;
            break;
        }
    }
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!((done["size"].as_str(), done["seconds"].as_str()), (Some("1280x720"), Some("8")));
    let bytes = auth(http.get(format!("{api}/v1/videos/{id}/content"))).send().await.unwrap().bytes().await.unwrap();
    assert_eq!(&bytes[4..8], b"ftyp");
    // The Gemini side sees the same job as an operation.
    let raw_id = id.trim_start_matches("video_");
    let v: Value = auth(http.get(format!("{api}/v1beta/models/veo/operations/{raw_id}"))).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["done"], true);
    assert!(v["response"]["generateVideoResponse"]["generatedSamples"][0]["video"]["uri"].as_str().unwrap().ends_with(":download?alt=media"));

    // 12. Without a key programs may use it, but no page that is open in a browser.
    state.config.write().await.extra.insert("geminiApi".into(), json!({ "enabled": true, "host": "127.0.0.1", "port": 0 }));
    punibot_core::gemini_api::sync(&state).await;
    let open = format!("http://{}", punibot_core::gemini_api::status().running.unwrap());
    let models = || http.get(format!("{open}/v1/models"));
    assert_eq!(models().send().await.unwrap().status(), 200);
    assert_eq!(models().header("Origin", "http://localhost:3000").send().await.unwrap().status(), 200);
    assert_eq!(models().header("Origin", "https://evil.example").send().await.unwrap().status(), 403);

    // Turning it off stops the server.
    state.config.write().await.extra.insert("geminiApi".into(), json!({ "enabled": false }));
    punibot_core::gemini_api::sync(&state).await;
    assert!(punibot_core::gemini_api::status().running.is_none());
    let _ = std::fs::remove_dir_all(&home);
}
