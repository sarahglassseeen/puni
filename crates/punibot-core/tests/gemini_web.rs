//! Gemini Web provider against a fake Gemini web app: session setup, model
//! discovery, the tool bridge, live text, retries and kept cookies.

use punibot_core::config::{resolve_model_runtime, Config, ProviderConfig};
use punibot_core::providers::{stream_chat, ErrorKind, StreamChunk};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What the fake server saw: (path, headers, body) per request.
type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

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

fn frame(text: &str) -> String {
    let payload = json!([null, "c_1", null, null, [["rc_1", [text]]]]).to_string();
    json!([["wrb.fr", null, payload]]).to_string()
}

fn label(text: &str) -> String {
    let payload = json!([null, null, {"7": ["", null, null, null, null, [text]], "44": true}]).to_string();
    json!([["wrb.fr", null, payload]]).to_string()
}

fn stream_body(frames: &[String]) -> String {
    let mut s = String::from(")]}'\n\n");
    for f in frames {
        s.push_str(&format!("{}\n{f}\n", f.len()));
    }
    s.push_str("[[\"e\",4,null,null,123]]\n");
    s
}

async fn fake_gemini(answers: Vec<String>, seen: Seen) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let answers = Arc::new(Mutex::new(answers.into_iter()));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (answers, seen) = (answers.clone(), seen.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                // Read the head, then the body by content-length.
                let (head, body) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_string();
                        let len = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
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
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                seen.lock().unwrap().push((path.clone(), head.clone(), body));
                let (status, extra, out) = if path.split('?').next().unwrap_or("").ends_with("/app") {
                    (
                        "200 OK",
                        "set-cookie: NID=fresh; Path=/; Secure\r\n",
                        r#"<script>WIZ_global_data = {"SNlM0e":"TOKEN_1","cfb2h":"boq_bl","FdrFJe":"sid_9","TuX5cc":"vi","qKIAYe":"feeds/x"};</script>"#.to_string(),
                    )
                } else if path.contains("/_/BardChatUi/data/batchexecute") {
                    ("200 OK", "", models_body())
                } else if path.contains("/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate") {
                    let next = answers.lock().unwrap().next().unwrap_or_default();
                    ("200 OK", "set-cookie: __Secure-1PSIDTS=rotated; Path=/\r\n", next)
                } else {
                    ("404 Not Found", "", String::new())
                };
                let resp = format!("HTTP/1.1 {status}\r\ncontent-type: text/plain\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{out}", out.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

/// One scratch data folder for the whole test binary (never the user's real
/// one): the environment is shared by tests running in parallel.
fn test_home() -> std::path::PathBuf {
    static HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let home = std::env::temp_dir().join(format!("punibot-gw-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("PUNIBOT_HOME", &home);
        home
    })
    .clone()
}

fn tools() -> Vec<Value> {
    vec![json!({"type": "function", "function": {"name": "read_file", "description": "Read a file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}})]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gemini_web_bridges_tools_streams_text_and_keeps_cookies() {
    let home = test_home();

    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let tool_answer = stream_body(&[label("Looking at the files"), frame("```json\n{\"tool_calls\":[{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.txt\"}}]}\n```")]);
    let canned = stream_body(&[frame("Something went wrong.")]);
    let text_answer = stream_body(&[frame("```json\n{\"content\":\"Xin ch"), frame("```json\n{\"content\":\"Xin chào [cite: 2]!\"}\n```")]);
    let base = fake_gemini(vec![tool_answer, canned, text_answer], seen.clone()).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.provider = "gemini_web".into();
    cfg.agents.defaults.model = "gemini-fast".into();
    let mut p = ProviderConfig { api_key: Some("Cookie: __Secure-1PSID=psid; __Secure-1PSIDTS=ts".into()), api_base: Some(base.clone()), ..Default::default() };
    p.extra.insert("authUser".into(), json!("2"));
    cfg.providers.insert("gemini_web".into(), p);
    let rt = resolve_model_runtime(&cfg, None);
    assert_eq!(rt.backend, "gemini_web");
    assert_eq!(rt.account.as_deref(), Some("2"));
    let http = reqwest::Client::new();

    // 1. A tool call through the bridge.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let msgs = vec![json!({"role": "user", "content": "read a.txt"})];
    let r = stream_chat(&http, &rt, "You are punibot.", &msgs, &tools(), tx, cancel_rx.clone()).await.unwrap();
    assert_eq!(r.finish_reason, "tool_calls");
    assert_eq!(r.tool_calls.len(), 1);
    assert_eq!(r.tool_calls[0].name, "read_file");
    assert_eq!(r.tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
    assert_eq!(r.reasoning, "Looking at the files");
    let mut reasoning_live = false;
    while let Ok(c) = rx.try_recv() {
        reasoning_live |= matches!(c, StreamChunk::ReasoningDelta(ref t) if t.contains("Looking"));
        assert!(!matches!(c, StreamChunk::TextDelta(_)), "a tool call shows no text");
    }
    assert!(reasoning_live);

    // 2. The canned error reply is retried; the answer streams and is cleaned.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut msgs = msgs.clone();
    msgs.push(r.assistant_message());
    msgs.push(json!({"role": "tool", "tool_call_id": r.tool_calls[0].id, "content": "hello"}));
    let r2 = stream_chat(&http, &rt, "You are punibot.", &msgs, &tools(), tx, cancel_rx.clone()).await.unwrap();
    assert_eq!(r2.content, "Xin chào!");
    assert!(r2.tool_calls.is_empty());
    let mut shown = String::new();
    while let Ok(c) = rx.try_recv() {
        match c {
            StreamChunk::TextDelta(t) => shown.push_str(&t),
            StreamChunk::Reset => shown.clear(),
            _ => {}
        }
    }
    assert_eq!(shown, "Xin chào!");

    // What went over the wire.
    let seen = seen.lock().unwrap().clone();
    let paths: Vec<&str> = seen.iter().map(|(p, _, _)| p.split('?').next().unwrap()).collect();
    assert_eq!(paths.iter().filter(|p| p.ends_with("/app")).count(), 1, "one session for all calls: {paths:?}");
    assert!(paths[0].starts_with("/u/2/app"), "account slot: {paths:?}");
    let gens: Vec<&(String, String, String)> = seen.iter().filter(|(p, _, _)| p.contains("StreamGenerate")).collect();
    assert_eq!(gens.len(), 3);
    let (path, head, body) = gens[0];
    assert!(path.contains("bl=boq_bl") && path.contains("f.sid=sid_9") && path.contains("hl=vi") && path.contains("rt=c"), "{path}");
    let head_lc = head.to_lowercase();
    assert!(head_lc.contains("x-goog-ext-525001261-jspb: [1,null,null,null,\"flash-id\""), "{head}");
    assert!(head_lc.contains("nid=fresh"), "cookies from the app page are kept: {head}");
    let decode = |v: &str| urlencoding::decode(&v.replace('+', " ")).unwrap().into_owned();
    let form: Vec<(String, String)> = body.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (decode(k), decode(v))).collect();
    assert_eq!(form.iter().find(|(k, _)| k == "at").map(|(_, v)| v.as_str()), Some("TOKEN_1"));
    let freq: Value = serde_json::from_str(&form.iter().find(|(k, _)| k == "f.req").unwrap().1).unwrap();
    let inner: Value = serde_json::from_str(freq[1].as_str().unwrap()).unwrap();
    let prompt = inner[0][0].as_str().unwrap();
    assert!(prompt.contains("- name: read_file") && prompt.contains("User: read a.txt") && prompt.contains("System: You are punibot."));
    // Later calls send the cookie Google rotated on the first answer.
    assert!(gens[2].1.contains("__Secure-1PSIDTS=rotated"), "{}", gens[2].1);
    let saved = std::fs::read_to_string(home.join("auth").join("gemini_web.json")).unwrap();
    assert!(saved.contains("rotated"));
}

/// (The file's text used to be the answer: nothing was written, nobody asked.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_cannot_be_read_is_asked_for_again() {
    let _home = test_home();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    // Quotes that end the text of the file too early; then the call without its wrapper.
    let broken = stream_body(&[frame("```json\n{\"content\":\"Mình ghi tệp.\",\"tool_calls\":[{\"name\":\"write_file\",\"arguments\":{\"path\":\"a.txt\",\"content\":\"say \"hi\" now\"}}]}\n```")]);
    let bare = stream_body(&[frame("```json\n{\"name\":\"write_file\",\"arguments\":{\"path\":\"a.txt\",\"content\":\"say hi\"}}\n```")]);
    let base = fake_gemini(vec![broken, bare], seen.clone()).await;
    let mut cfg = Config::default();
    cfg.agents.defaults.provider = "gemini_web".into();
    cfg.agents.defaults.model = "gemini-fast".into();
    cfg.providers.insert("gemini_web".into(), ProviderConfig { api_key: Some("psid-of-a-writer".into()), api_base: Some(base), ..Default::default() });
    let rt = resolve_model_runtime(&cfg, None);
    let tools = vec![json!({"type": "function", "function": {"name": "write_file", "description": "Write a file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}}})];

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let r = stream_chat(&reqwest::Client::new(), &rt, "", &[json!({"role": "user", "content": "write a.txt"})], &tools, tx, cancel_rx).await.unwrap();
    assert!(r.finish_reason == "tool_calls" && r.content.is_empty(), "{}", r.content);
    assert_eq!(r.tool_calls.len(), 1);
    assert_eq!(serde_json::from_str::<Value>(&r.tool_calls[0].arguments).unwrap(), json!({"path": "a.txt", "content": "say hi"}));

    // What was said beside the first try does not stay on the screen.
    let (mut shown, mut told) = (String::new(), 0);
    while let Ok(c) = rx.try_recv() {
        match c {
            StreamChunk::TextDelta(t) => shown.push_str(&t),
            StreamChunk::Reset => shown.clear(),
            StreamChunk::Notice(_) => {
                told += 1;
                assert_eq!(shown, "");
            }
            _ => {}
        }
    }
    assert!(told == 1 && shown.is_empty(), "{told} {shown}");
    let prompts: Vec<String> = seen.lock().unwrap().iter().filter(|(p, _, _)| p.contains("StreamGenerate")).map(|(_, _, b)| urlencoding::decode(&b.replace('+', " ")).unwrap().into_owned()).collect();
    assert_eq!(prompts.len(), 2);
    assert!(!prompts[0].contains("could not be used") && prompts[1].contains("Your previous reply could not be used"), "{}", prompts[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gemini_web_lists_models_and_tells_a_long_prompt_from_a_bad_one() {
    let _home = test_home();
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let rejected = format!(")]}}'\n\n{}\n", r#"[["wrb.fr",null,null,null,null,[3]]]"#);
    let base = fake_gemini(vec![rejected.clone(), rejected], seen).await;
    let mut cfg = Config::default();
    cfg.providers.insert("gemini_web".into(), ProviderConfig { api_key: Some("psid-only-value".into()), api_base: Some(base), ..Default::default() });
    let http = reqwest::Client::new();
    let ids = punibot_core::model_list::list_models(&http, &cfg, "gemini_web").await.unwrap();
    assert_eq!(ids, vec!["gemini-3-flash".to_string()]);

    cfg.agents.defaults.provider = "gemini_web".into();
    cfg.agents.defaults.model = String::new();
    let rt = resolve_model_runtime(&cfg, None);
    let ask = |text: String| {
        let (http, rt) = (http.clone(), rt.clone());
        async move {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let (_c, cancel_rx) = tokio::sync::watch::channel(false);
            stream_chat(&http, &rt, "", &[json!({"role": "user", "content": text})], &[], tx, cancel_rx).await.unwrap_err()
        }
    };
    // Nothing is cut out of a short chat: its length is not what is wrong.
    let err = ask("hi".into()).await;
    assert!(err.kind == ErrorKind::BadRequest && !err.message.contains("too long"), "{err:?}");
    // A long one is shortened and sent again.
    let err = ask("một câu dài ".repeat(12_000)).await;
    assert!(err.kind == ErrorKind::Overflow && err.message.contains("too long"), "{err:?}");
}
