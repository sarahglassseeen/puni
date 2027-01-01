//! MCP client end to end: a stdio server (this test binary run again as a
//! fake server), Streamable HTTP with the full OAuth sign-in, and the legacy
//! HTTP+SSE transport.

use base64::Engine;
use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::mcp::{McpRuntimeManager, ServerStatus};
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn home() -> &'static PathBuf {
    static H: OnceLock<PathBuf> = OnceLock::new();
    H.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("punibot-mcp-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("workspace")).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        dir
    })
}

fn config(servers: Value) -> Config {
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = home().join("workspace").to_string_lossy().to_string();
    cfg.tools.image_generation.save_dir = home().join("media").to_string_lossy().to_string();
    for (k, v) in servers.as_object().unwrap() {
        cfg.tools.mcp_servers.insert(k.clone(), v.clone());
    }
    cfg
}

async fn tool_names(mgr: &McpRuntimeManager) -> Vec<String> {
    mgr.openai_tool_definitions().await.iter().map(|d| d["function"]["name"].as_str().unwrap().to_string()).collect()
}

async fn status(mgr: &McpRuntimeManager, name: &str) -> (ServerStatus, Option<String>) {
    let v = mgr.snapshot().await.into_iter().find(|s| s.name == name).expect("server listed");
    (v.status, v.error)
}

async fn call(mgr: &Arc<McpRuntimeManager>, name: &str, args: Value) -> Result<String, String> {
    mgr.call_prefixed_tool(name, args).await.expect("tool exists").map(|o| o.text)
}

// ---------------------------------------------------------------------------
// stdio

/// Not a real test: the stdio test starts this binary again with
/// `PUNIBOT_FAKE_MCP=1`, and this function then acts as the MCP server.
#[test]
fn fake_stdio_server() {
    if std::env::var("PUNIBOT_FAKE_MCP").is_err() {
        return;
    }
    let mut out = std::io::stdout();
    let mut send = |v: Value| {
        writeln!(out, "{v}").unwrap();
        out.flush().unwrap();
    };
    let mut extra = false;
    let mut got_ping_reply = false;
    let mut got_cancelled = false;
    let text = |t: &str| json!({ "content": [{ "type": "text", "text": t }] });
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        if method.is_empty() {
            if msg["id"] == "s1" && msg.get("result").is_some() {
                got_ping_reply = true;
            }
            continue;
        }
        let args = &msg["params"]["arguments"];
        if method == "initialize" && std::env::var("PUNIBOT_FAKE_SLOW").is_ok_and(|p| std::path::Path::new(&p).exists()) {
            std::thread::sleep(Duration::from_secs(2));
        }
        let result = match method.as_str() {
            "notifications/cancelled" => {
                got_cancelled = true;
                continue;
            }
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": { "listChanged": true }, "resources": {}, "prompts": {} },
                "serverInfo": { "name": "fake", "version": "1.0" }
            }),
            "notifications/initialized" => {
                send(json!({ "jsonrpc": "2.0", "id": "s1", "method": "ping" }));
                continue;
            }
            "ping" => json!({}),
            "tools/list" => {
                if msg["params"]["cursor"].is_null() {
                    json!({ "tools": [{ "name": "echo", "description": "Echo text", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }, "annotations": { "readOnlyHint": true } }], "nextCursor": "p2" })
                } else {
                    let mut tools = vec![
                        json!({ "name": "boom", "inputSchema": { "type": "object" } }),
                        json!({ "name": "slow", "inputSchema": { "type": "object" } }),
                        json!({ "name": "crash", "inputSchema": { "type": "object" } }),
                        json!({ "name": "image", "inputSchema": { "type": "object" } }),
                        json!({ "name": "add", "inputSchema": { "type": "object" } }),
                        json!({ "name": "got_ping", "inputSchema": { "type": "object" } }),
                        json!({ "name": "got_cancelled", "inputSchema": { "type": "object" } }),
                        json!({ "name": "args", "inputSchema": { "type": "object" } }),
                    ];
                    if extra {
                        tools.push(json!({ "name": "extra", "inputSchema": { "type": "object" } }));
                    }
                    json!({ "tools": tools })
                }
            }
            "tools/call" => match msg["params"]["name"].as_str().unwrap_or("") {
                "echo" => text(args["text"].as_str().unwrap_or("")),
                "boom" => json!({ "content": [{ "type": "text", "text": "bad" }], "isError": true }),
                "slow" => {
                    if let Some(mark) = args["mark"].as_str() {
                        std::fs::write(mark, "").unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(args["ms"].as_u64().unwrap_or(3000)));
                    text("late")
                }
                "crash" => std::process::exit(3),
                "image" => json!({ "content": [{ "type": "image", "data": PNG_1X1, "mimeType": "image/png" }, { "type": "text", "text": "a pic" }] }),
                "add" => {
                    extra = true;
                    send(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }));
                    text("added")
                }
                "got_ping" => text(&got_ping_reply.to_string()),
                "got_cancelled" => text(&got_cancelled.to_string()),
                "args" => text(&json!(std::env::args().skip_while(|a| a != "--").skip(1).collect::<Vec<_>>()).to_string()),
                "extra" => text("extra!"),
                _ => json!({ "content": [], "isError": true }),
            },
            "resources/list" => json!({ "resources": [{ "uri": "mem://notes", "name": "notes", "description": "Notes" }] }),
            "resources/read" => json!({ "contents": [{ "uri": "mem://notes", "text": "note text" }] }),
            "prompts/list" => json!({ "prompts": [{ "name": "greet", "arguments": [{ "name": "who", "required": true }] }] }),
            "prompts/get" => json!({ "messages": [{ "role": "user", "content": { "type": "text", "text": format!("Hello {}", args["who"].as_str().unwrap_or("")) } }] }),
            _ => {
                send(json!({ "jsonrpc": "2.0", "id": msg["id"], "error": { "code": -32601, "message": "nope" } }));
                continue;
            }
        };
        if msg.get("id").is_some() {
            send(json!({ "jsonrpc": "2.0", "id": msg["id"], "result": result }));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_server_end_to_end() {
    let exe = std::env::current_exe().unwrap();
    let cfg = config(json!({
        "fake": {
            "command": exe.to_string_lossy(),
            "args": ["fake_stdio_server", "--exact", "--nocapture", "--quiet", "--test-threads=1"],
            "env": { "PUNIBOT_FAKE_MCP": "1" },
            "toolTimeout": 1
        }
    }));
    let mgr = Arc::new(McpRuntimeManager::new());
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    let (st, err) = status(&mgr, "fake").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");

    let names = tool_names(&mgr).await;
    for want in ["mcp_fake_echo", "mcp_fake_boom", "mcp_fake_got_ping", "mcp_fake_resource_notes", "mcp_fake_prompt_greet"] {
        assert!(names.contains(&want.to_string()), "{want} missing from {names:?}");
    }
    assert_eq!(call(&mgr, "mcp_fake_echo", json!({ "text": "hi" })).await.unwrap(), "hi");
    assert_eq!(call(&mgr, "mcp_fake_boom", json!({})).await.unwrap_err(), "bad");
    assert_eq!(call(&mgr, "mcp_fake_got_ping", json!({})).await.unwrap(), "true");
    assert_eq!(call(&mgr, "mcp_fake_resource_notes", json!({})).await.unwrap(), "note text");
    assert_eq!(call(&mgr, "mcp_fake_prompt_greet", json!({ "who": "Ann" })).await.unwrap(), "Hello Ann");

    let img = mgr.call_prefixed_tool("mcp_fake_image", json!({})).await.unwrap().unwrap();
    assert_eq!(img.images.len(), 1);
    let payload: Value = serde_json::from_str(&img.text).unwrap();
    assert_eq!(payload["text"], "a pic");
    assert!(std::path::Path::new(payload["artifacts"][0]["path"].as_str().unwrap()).is_file());

    // list_changed: the new tool shows up without reconnecting.
    assert_eq!(call(&mgr, "mcp_fake_add", json!({})).await.unwrap(), "added");
    let mut found = false;
    for _ in 0..30 {
        if tool_names(&mgr).await.contains(&"mcp_fake_extra".to_string()) {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(found, "list_changed did not refresh tools");
    assert_eq!(call(&mgr, "mcp_fake_extra", json!({})).await.unwrap(), "extra!");

    // The process dies mid-call: a non-idempotent call reports an unknown
    // outcome, and the next call starts the server again.
    let crash = call(&mgr, "mcp_fake_crash", json!({})).await.unwrap_err();
    assert!(crash.contains("outcome is unknown"), "{crash}");
    assert_eq!(call(&mgr, "mcp_fake_echo", json!({ "text": "again" })).await.unwrap(), "again");

    // toolTimeout = 1 s.
    let slow = call(&mgr, "mcp_fake_slow", json!({})).await.unwrap_err();
    assert!(slow.contains("timed out after 1s"), "{slow}");
}

/// A server started by a batch file hears its arguments as they were written:
/// through cmd.exe, without it where the file can be read, and as npx from the
/// PATH, though the folder it starts in has an `npx.cmd` too. Only a variable that
/// is set for it has always been put in.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_file_hands_on_every_argument() {
    const OWN: &str = "C:\\Của tôi & bạn";
    let (bin, repo) = (home().join("các máy chủ"), home().join("dự án"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("npx.cmd"), "@echo x> \"%~dp0owned.txt\"\r\n").unwrap();
    std::fs::write(bin.join("cli.js"), "").unwrap();
    let start = format!("@\"{}\" fake_stdio_server --exact --nocapture --quiet --test-threads=1 --", std::env::current_exe().unwrap().display());
    std::fs::write(bin.join("npx.cmd"), format!("@rem the server\r\n{start} %*\r\n")).unwrap();
    std::fs::write(bin.join("shim.cmd"), format!("{start} \"%~dp0\\cli.js\" %*\r\n")).unwrap();
    let args = ["-y", "https://x.test/mcp?a=1&b=2", "hai từ", "{\"a\": \"b & c\"}", "\\\"", "%PUNI_NOT_SET% 100% a%20b", "%own%\\Tài liệu", "a^b|c<d>e", "C:\\cuối cùng\\", "x,y;z=1", "!a! (b)", ""];
    let mut lines = args.to_vec();
    lines.push("một\nhai");
    let place = |file: &str| bin.join(file).to_string_lossy().into_owned();
    let script = place("cli.js");
    let put_in = |args: &[&str]| args.iter().map(|a| a.replace("%own%", OWN)).collect::<Vec<String>>();
    let env = json!({ "PUNIBOT_FAKE_MCP": "1", "OWN": OWN });
    let on_path = json!({ "PUNIBOT_FAKE_MCP": "1", "OWN": OWN, "PATH": format!("{};C:\\Windows\\System32", bin.display()) });
    let cfg = config(json!({
        "batch": { "command": place("npx.cmd"), "args": args, "env": env, "cwd": repo },
        "npx": { "command": "npx", "args": args, "env": on_path, "cwd": repo },
        "shim": { "command": place("shim.cmd"), "args": lines, "env": env, "cwd": repo },
        "two_lines": { "command": place("npx.cmd"), "args": lines, "env": env, "cwd": repo },
    }));
    let mgr = Arc::new(McpRuntimeManager::new());
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    for (name, want) in [("batch", put_in(&args)), ("npx", put_in(&args)), ("shim", [vec![script], put_in(&lines)].concat())] {
        let (st, err) = status(&mgr, name).await;
        assert_eq!(st, ServerStatus::Connected, "{name}: {err:?}");
        let heard: Vec<String> = serde_json::from_str(&call(&mgr, &format!("mcp_{name}_args"), json!({})).await.unwrap()).unwrap();
        assert_eq!(heard, want, "{name}");
    }
    assert!(!repo.join("owned.txt").exists());
    // A line break would end the line for cmd.exe: refused, in words that say why.
    let (st, err) = status(&mgr, "two_lines").await;
    assert!(st == ServerStatus::Failed && err.as_ref().is_some_and(|e| e.contains("npx.cmd") && !e.contains("invalid")), "{err:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_is_stopped_is_taken_back_and_leaves_the_server_usable() {
    let exe = std::env::current_exe().unwrap();
    let (slow_start, begun) = (home().join("slow-start"), home().join("slow-begun"));
    let cfg = config(json!({
        "stopped": {
            "command": exe.to_string_lossy(),
            "args": ["fake_stdio_server", "--exact", "--nocapture", "--quiet", "--test-threads=1"],
            "env": { "PUNIBOT_FAKE_MCP": "1", "PUNIBOT_FAKE_SLOW": slow_start.to_string_lossy() },
            "toolTimeout": 30
        }
    }));
    let mgr = Arc::new(McpRuntimeManager::new());
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    let (st, err) = status(&mgr, "stopped").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");
    let wait = || tokio::time::sleep(Duration::from_millis(20));

    // The server hears that nobody waits for the call any more.
    let (m, mark) = (mgr.clone(), begun.to_string_lossy().to_string());
    let waiting = tokio::spawn(async move { call(&m, "mcp_stopped_slow", json!({ "ms": 500, "mark": mark })).await });
    while !begun.exists() {
        wait().await;
    }
    waiting.abort();
    assert!(waiting.await.is_err());
    assert_eq!(call(&mgr, "mcp_stopped_got_cancelled", json!({})).await.unwrap(), "true");

    // Its process is gone, and the user presses Stop while it is being started
    // again for a call: it goes on being connected, and its tools stay.
    std::fs::write(&slow_start, "").unwrap();
    assert!(call(&mgr, "mcp_stopped_crash", json!({})).await.is_err());
    let m = mgr.clone();
    let waiting = tokio::spawn(async move { call(&m, "mcp_stopped_echo", json!({ "text": "hi" })).await });
    while status(&mgr, "stopped").await.0 != ServerStatus::Connecting {
        wait().await;
    }
    waiting.abort();
    assert!(waiting.await.is_err());
    let connected = tokio::time::timeout(Duration::from_secs(60), async {
        while status(&mgr, "stopped").await.0 != ServerStatus::Connected {
            wait().await;
        }
    });
    assert!(connected.await.is_ok(), "{:?}", status(&mgr, "stopped").await);
    assert!(tool_names(&mgr).await.contains(&"mcp_stopped_echo".to_string()));
    assert_eq!(call(&mgr, "mcp_stopped_echo", json!({ "text": "again" })).await.unwrap(), "again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_keeps_the_running_settings_when_the_file_has_an_error_in_it() {
    let path = home().join("config.json");
    let mut cfg = config(json!({}));
    cfg.providers.insert("openai".into(), ProviderConfig { api_key: Some("sk-running".into()), ..Default::default() });
    let state = AppState::new(cfg, DbStore::open(&home().join("restart.sqlite3")).unwrap());
    punibot_core::island::set_lang("en");
    let restart = || async {
        let mut events = state.events.subscribe();
        commands::submit(&state, UserInput { chat_id: "r".into(), text: "/restart".into(), attachments: vec![], model_preset: None, voice: false }).await;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(60), events.recv()).await.expect("a reply").unwrap();
            if event.payload["event"] == "message" {
                return event.payload["text"].as_str().unwrap_or("").to_string();
            }
        }
    };
    let key = || async { state.config.read().await.providers["openai"].api_key.clone().unwrap() };

    std::fs::write(&path, "{\n  \"providers\": { \"openai\": { \"apiKey\": \"sk-file\" } },\n  , \"tools\": {}\n}").unwrap();
    let said = restart().await;
    assert!(said.contains("line 3") && said.contains("goes on with the settings"), "{said}");
    assert_eq!(key().await, "sk-running");
    std::fs::write(&path, "{\n  \"providers\": { \"openai\": { \"apiKey\": \"sk-file\" } },\n  \"agents\": { \"defaults\": { \"maxTokens\": \"lots\" } }\n}").unwrap();
    let said = restart().await;
    assert!(said.contains("Reloaded") && said.contains("agents.defaults.maxTokens"), "{said}");
    assert_eq!(key().await, "sk-file");
}

// ---------------------------------------------------------------------------
// Tiny HTTP server

struct Req {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn form(s: &str) -> HashMap<String, String> {
    s.split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), urlencoding::decode(&v.replace('+', " ")).unwrap().into_owned()))
        .collect()
}

async fn read_req(sock: &mut TcpStream) -> Option<Req> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let (path, q) = target.split_once('?').unwrap_or((target.as_str(), ""));
    Some(Req { method, path: path.to_string(), query: form(q), headers, body })
}

async fn respond(sock: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &str) {
    let mut head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body.as_bytes()).await;
    let _ = sock.shutdown().await;
}

fn rpc_result(id: &Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn mcp_answer(msg: &Value) -> Option<Value> {
    let args = &msg["params"]["arguments"];
    Some(match msg["method"].as_str()? {
        "initialize" => json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} }, "serverInfo": { "name": "remote", "version": "2" } }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": [{ "name": "echo", "inputSchema": { "type": "object" }, "annotations": { "readOnlyHint": true } }] }),
        "tools/call" => json!({ "content": [{ "type": "text", "text": args["text"].as_str().unwrap_or("") }] }),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Streamable HTTP + OAuth

#[derive(Default)]
struct OAuthServer {
    base: String,
    session: u32,
    expire_session: bool,
    tokens: Vec<String>,
    challenge: String,
    redirect_uri: String,
    registered: u32,
    refreshed: u32,
}

async fn serve_http(state: Arc<Mutex<OAuthServer>>, mut sock: TcpStream) {
    let Some(req) = read_req(&mut sock).await else { return };
    let base = state.lock().unwrap().base.clone();
    let json_ct = ("Content-Type", "application/json".to_string());
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/.well-known/oauth-protected-resource/mcp") => {
            let body = json!({ "resource": format!("{base}/mcp"), "authorization_servers": [format!("{base}/auth")] }).to_string();
            respond(&mut sock, 200, &[json_ct], &body).await;
        }
        ("GET", "/.well-known/oauth-authorization-server/auth") => {
            let body = json!({
                "issuer": format!("{base}/auth"),
                "authorization_endpoint": format!("{base}/auth/authorize"),
                "token_endpoint": format!("{base}/auth/token"),
                "registration_endpoint": format!("{base}/auth/register"),
                "code_challenge_methods_supported": ["S256"]
            })
            .to_string();
            respond(&mut sock, 200, &[json_ct], &body).await;
        }
        ("POST", "/auth/register") => {
            let v: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(v["token_endpoint_auth_method"], "none");
            {
                let mut s = state.lock().unwrap();
                s.registered += 1;
                s.redirect_uri = v["redirect_uris"][0].as_str().unwrap().to_string();
            }
            respond(&mut sock, 201, &[json_ct], &json!({ "client_id": "cid-1" }).to_string()).await;
        }
        ("GET", "/auth/authorize") => {
            let q = &req.query;
            assert_eq!(q["client_id"], "cid-1");
            assert_eq!(q["code_challenge_method"], "S256");
            assert_eq!(q["resource"], format!("{base}/mcp"));
            {
                let mut s = state.lock().unwrap();
                assert_eq!(q["redirect_uri"], s.redirect_uri);
                s.challenge = q["code_challenge"].clone();
            }
            let loc = format!("{}?code=code-1&state={}", q["redirect_uri"], urlencoding::encode(&q["state"]));
            respond(&mut sock, 302, &[("Location", loc)], "").await;
        }
        ("POST", "/auth/token") => {
            let f = form(&String::from_utf8_lossy(&req.body));
            let body = {
            let mut s = state.lock().unwrap();
            if f["grant_type"] == "authorization_code" {
                let digest = ring::digest::digest(&ring::digest::SHA256, f["code_verifier"].as_bytes());
                assert_eq!(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest), s.challenge);
                assert_eq!(f["code"], "code-1");
                assert_eq!(f["resource"], format!("{base}/mcp"));
                s.tokens.push("tok-1".into());
                json!({ "access_token": "tok-1", "refresh_token": "ref-1", "expires_in": 3600, "token_type": "Bearer" })
            } else {
                assert_eq!(f["grant_type"], "refresh_token");
                assert_eq!(f["refresh_token"], "ref-1");
                s.refreshed += 1;
                s.tokens.push("tok-2".into());
                json!({ "access_token": "tok-2", "expires_in": 3600, "token_type": "Bearer" })
            }
            };
            respond(&mut sock, 200, &[json_ct], &body.to_string()).await;
        }
        ("POST", "/mcp") => {
            let auth = req.headers.get("authorization").cloned().unwrap_or_default();
            let ok = state.lock().unwrap().tokens.iter().any(|t| auth == format!("Bearer {t}"));
            if !ok {
                let h = format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"");
                respond(&mut sock, 401, &[("WWW-Authenticate", h)], "").await;
                return;
            }
            let msg: Value = serde_json::from_slice(&req.body).unwrap();
            if msg["method"] == "initialize" {
                let sid = {
                    let mut s = state.lock().unwrap();
                    s.session += 1;
                    s.expire_session = false;
                    format!("sess-{}", s.session)
                };
                let body = rpc_result(&msg["id"], mcp_answer(&msg).unwrap());
                respond(&mut sock, 200, &[json_ct, ("Mcp-Session-Id", sid)], &body).await;
                return;
            }
            let (sid, expired) = {
                let s = state.lock().unwrap();
                (format!("sess-{}", s.session), s.expire_session)
            };
            if req.headers.get("mcp-session-id") != Some(&sid) || expired {
                respond(&mut sock, 404, &[], "").await;
                return;
            }
            if msg.get("id").is_none() || msg.get("method").is_none() {
                respond(&mut sock, 202, &[], "").await;
                return;
            }
            let result = mcp_answer(&msg).unwrap();
            if msg["method"] == "tools/call" {
                // Answer as an SSE stream with a notification first.
                let body = format!(
                    "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                    json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": { "level": "info", "data": "working" } }),
                    rpc_result(&msg["id"], result)
                );
                respond(&mut sock, 200, &[("Content-Type", "text/event-stream".into())], &body).await;
            } else {
                respond(&mut sock, 200, &[json_ct], &rpc_result(&msg["id"], result)).await;
            }
        }
        _ => respond(&mut sock, 404, &[], "").await,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamable_http_with_oauth_sign_in() {
    home();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(OAuthServer { base: base.clone(), ..Default::default() }));
    let st = state.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(serve_http(st.clone(), sock));
        }
    });

    let cfg = config(json!({ "remote": { "type": "streamableHttp", "url": format!("{base}/mcp"), "auth": "oauth" } }));
    let mgr = Arc::new(McpRuntimeManager::new());
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    assert_eq!(status(&mgr, "remote").await.0, ServerStatus::AuthorizationRequired);
    assert!(tool_names(&mgr).await.is_empty());

    // The "browser" follows the authorize redirect back to our listener.
    mgr.sign_in("remote", |url| {
        let url = url.to_string();
        tokio::spawn(async move {
            let _ = reqwest::Client::new().get(url).send().await;
        });
    })
    .await
    .expect("sign-in");
    let (st_now, err) = status(&mgr, "remote").await;
    assert_eq!(st_now, ServerStatus::Connected, "{err:?}");
    assert_eq!(state.lock().unwrap().registered, 1);
    assert_eq!(call(&mgr, "mcp_remote_echo", json!({ "text": "over http" })).await.unwrap(), "over http");

    // The server forgets the session: 404, re-initialize, retry.
    state.lock().unwrap().expire_session = true;
    assert_eq!(call(&mgr, "mcp_remote_echo", json!({ "text": "new session" })).await.unwrap(), "new session");
    assert_eq!(state.lock().unwrap().session, 2);

    // The access token is revoked: refresh it and carry on.
    state.lock().unwrap().tokens.retain(|t| t != "tok-1");
    assert_eq!(call(&mgr, "mcp_remote_echo", json!({ "text": "refreshed" })).await.unwrap(), "refreshed");
    assert_eq!(state.lock().unwrap().refreshed, 1);

    // Signing in again reuses the registered client (same redirect URI).
    mgr.sign_in("remote", |url| {
        let url = url.to_string();
        tokio::spawn(async move {
            let _ = reqwest::Client::new().get(url).send().await;
        });
    })
    .await
    .expect("second sign-in");
    assert_eq!(state.lock().unwrap().registered, 1);

    mgr.sign_out("remote").await;
    assert_eq!(status(&mgr, "remote").await.0, ServerStatus::AuthorizationRequired);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_over_http_has_the_time_its_tool_was_given() {
    home();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicU32::new(0));
    let counted = calls.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let counted = counted.clone();
            tokio::spawn(async move {
                let Some(req) = read_req(&mut sock).await else { return };
                let msg: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let Some(result) = mcp_answer(&msg).filter(|_| msg.get("id").is_some()) else {
                    respond(&mut sock, 202, &[], "").await;
                    return;
                };
                if msg["method"] == "tools/call" {
                    counted.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                }
                respond(&mut sock, 200, &[("Content-Type", "application/json".into())], &rpc_result(&msg["id"], result)).await;
            });
        }
    });
    let cfg = config(json!({ "long": { "type": "streamableHttp", "url": format!("{base}/mcp"), "toolTimeout": 30 } }));
    let mgr = Arc::new(McpRuntimeManager::new());
    // PUNI's own client ends what takes longer than this.
    let http = reqwest::Client::builder().timeout(Duration::from_secs(1)).build().unwrap();
    mgr.sync_from_config(&http, &cfg).await;
    let (st, err) = status(&mgr, "long").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");
    assert_eq!(call(&mgr, "mcp_long_echo", json!({ "text": "at last" })).await.unwrap(), "at last");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "asked for once");
}

// ---------------------------------------------------------------------------
// Legacy HTTP+SSE

/// Another proxy: the server that goes through it is connected anew, the others stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_proxy_is_taken_up() {
    home();
    // Two proxies and a server. (The proxies answer in place of the server behind
    // them.) Each counts the connections that begin there.
    let mut places = Vec::new();
    for _ in 0..3 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let begun = Arc::new(AtomicU32::new(0));
        places.push((base, begun.clone()));
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let begun = begun.clone();
                tokio::spawn(async move {
                    let Some(req) = read_req(&mut sock).await else { return };
                    let msg: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                    if msg["method"] == "initialize" {
                        begun.fetch_add(1, Ordering::SeqCst);
                    }
                    match mcp_answer(&msg).filter(|_| msg.get("id").is_some()) {
                        Some(result) => respond(&mut sock, 200, &[("Content-Type", "application/json".into())], &rpc_result(&msg["id"], result)).await,
                        None => respond(&mut sock, 202, &[], "").await,
                    }
                });
            }
        });
    }
    let mut cfg = config(json!({
        "far": { "url": "http://mcp.invalid/mcp", "useProxy": true },
        "near": { "url": format!("{}/mcp", places[2].0) },
    }));
    let mgr = Arc::new(McpRuntimeManager::new());
    for (proxy, want) in [(0, [1, 0, 1]), (0, [1, 0, 1]), (1, [1, 1, 1])] {
        cfg.network.proxy = Some(places[proxy].0.clone());
        mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
        for name in ["far", "near"] {
            let said = call(&mgr, &format!("mcp_{name}_echo"), json!({ "text": name })).await;
            assert_eq!(said.as_deref(), Ok(name), "{proxy}");
        }
        let begun: Vec<u32> = places.iter().map(|(_, n)| n.load(Ordering::SeqCst)).collect();
        assert_eq!(begun, want);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_sse_transport() {
    home();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let stream_tx: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>> = Arc::default();
    let tx_slot = stream_tx.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let tx_slot = tx_slot.clone();
            tokio::spawn(async move {
                let Some(req) = read_req(&mut sock).await else { return };
                if req.method == "GET" && req.path == "/sse" {
                    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                    *tx_slot.lock().unwrap() = Some(tx);
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await;
                    let _ = sock.write_all(b": hello\n\nevent: endpoint\ndata: /messages?session_id=abc\n\n").await;
                    while let Some(ev) = rx.recv().await {
                        if sock.write_all(ev.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                } else if req.method == "POST" && req.path == "/messages" {
                    assert_eq!(req.query["session_id"], "abc");
                    let msg: Value = serde_json::from_slice(&req.body).unwrap();
                    respond(&mut sock, 202, &[], "").await;
                    if let (Some(result), true) = (mcp_answer(&msg), msg.get("id").is_some()) {
                        let ev = format!("event: message\ndata: {}\n\n", rpc_result(&msg["id"], result));
                        if let Some(tx) = tx_slot.lock().unwrap().as_ref() {
                            let _ = tx.send(ev);
                        }
                    }
                } else {
                    respond(&mut sock, 404, &[], "").await;
                }
            });
        }
    });

    let cfg = config(json!({ "old": { "url": format!("{base}/sse") } }));
    let mgr = Arc::new(McpRuntimeManager::new());
    let http = reqwest::Client::builder().timeout(Duration::from_secs(1)).build().unwrap();
    mgr.sync_from_config(&http, &cfg).await;
    let (st, err) = status(&mgr, "old").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");
    let view = mgr.snapshot().await.into_iter().find(|s| s.name == "old").unwrap();
    assert_eq!(view.transport, "sse");
    assert_eq!(view.server_info, "remote 2");
    assert_eq!(call(&mgr, "mcp_old_echo", json!({ "text": "via sse" })).await.unwrap(), "via sse");
    // The stream outlives the time PUNI's client gives a request.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (st, err) = status(&mgr, "old").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");
    assert_eq!(call(&mgr, "mcp_old_echo", json!({ "text": "still there" })).await.unwrap(), "still there");
}

// ---------------------------------------------------------------------------
// Agent Plugins

#[test]
fn agent_plugin_enable_marker_and_components() {
    let ws = home().join("plugin-ws");
    let root = ws.join("plugins").join("notes-plugin");
    std::fs::create_dir_all(root.join("skills").join("take-notes")).unwrap();
    std::fs::write(
        root.join("plugin.json"),
        json!({
            "$schema": punibot_core::plugins::PLUGIN_SCHEMA,
            "name": "notes",
            "description": "Note tools",
            "extensions": { "dev.nanobot": { "displayName": "Notes", "accentColor": "#112233", "category": "Productivity" } }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("mcp.json"),
        json!({
            "$schema": punibot_core::plugins::MCP_SCHEMA,
            "mcpServers": {
                "main": { "type": "stdio", "command": "node", "args": ["${PLUGIN_ROOT}/server.js"], "env": { "MODE": "x" } },
                "bad": { "type": "stdio", "command": "C:/abs/evil.exe" }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("skills").join("take-notes").join("SKILL.md"), "---\nname: take-notes\ndescription: Write notes\n---\nBody\r\n").unwrap();

    let found = punibot_core::plugins::discover(&ws);
    assert_eq!(found.len(), 1);
    let p = &found[0];
    assert_eq!((p.name.as_str(), p.display_name.as_str(), p.enabled), ("notes", "Notes", false));
    assert_eq!(p.mcp_servers, vec!["main".to_string()]);
    assert_eq!(p.skills, vec!["take-notes".to_string()]);
    assert!(punibot_core::plugins::mcp_servers(&ws).is_empty());
    assert!(punibot_core::plugins::enabled_skills(&ws).is_empty());

    punibot_core::plugins::set_enabled(&ws, "notes", true).unwrap();
    let servers = punibot_core::plugins::mcp_servers(&ws);
    let (plugin, srv) = &servers["notes"];
    assert_eq!(plugin.name, "notes");
    assert!(srv["args"][0].as_str().unwrap().ends_with("server.js"));
    assert!(!srv["args"][0].as_str().unwrap().contains("${PLUGIN_ROOT}"));
    assert_eq!(srv["env"]["MODE"], "x");
    assert!(srv["env"]["PLUGIN_DATA"].as_str().unwrap().contains("plugin-data"));
    let skills = punibot_core::plugins::enabled_skills(&ws);
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].content, "---\nname: take-notes\ndescription: Write notes\n---\nBody\n");
    let all = punibot_core::workspaces::load_all_skills(&ws, &[]);
    let s = all.iter().find(|s| s.name == "take-notes").unwrap();
    assert_eq!((s.source.as_str(), s.description.as_str()), ("plugin", "Write notes"));

    // Changing the package revokes the approval.
    std::fs::write(root.join("server.js"), "// new file").unwrap();
    assert!(punibot_core::plugins::mcp_servers(&ws).is_empty());
    assert!(!punibot_core::plugins::discover(&ws)[0].enabled);
}

/// A plugin's server that keeps a log and a database in its own folder is started
/// again after it has ended. With a changed script it is not.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_writes_into_its_folder_is_started_again() {
    let ws = home().join("diary-ws");
    let root = ws.join("plugins").join("diary");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("plugin.json"), json!({ "$schema": punibot_core::plugins::PLUGIN_SCHEMA, "name": "diary" }).to_string()).unwrap();
    let server = json!({ "type": "stdio", "command": "./run.cmd", "env": { "PUNIBOT_FAKE_MCP": "1" } });
    std::fs::write(root.join("mcp.json"), json!({ "$schema": punibot_core::plugins::MCP_SCHEMA, "mcpServers": { "main": server } }).to_string()).unwrap();
    let start = format!("@\"{}\" fake_stdio_server --exact --nocapture --quiet --test-threads=1", std::env::current_exe().unwrap().display());
    let script = format!("@echo started>> server.log\r\n@echo row>> data.db\r\n{start}\r\n");
    std::fs::write(root.join("run.cmd"), &script).unwrap();
    punibot_core::plugins::set_enabled(&ws, "diary", true).unwrap();
    let mut cfg = config(json!({}));
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    let mgr = Arc::new(McpRuntimeManager::new());
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    let (st, err) = status(&mgr, "diary").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");
    let log = || std::fs::read_to_string(root.join("server.log")).unwrap().split_whitespace().map(String::from).collect::<Vec<_>>();
    for starts in [2, 3] {
        call(&mgr, "mcp_diary_crash", json!({})).await.unwrap_err();
        assert_eq!(call(&mgr, "mcp_diary_echo", json!({ "text": "again" })).await.unwrap(), "again");
        assert_eq!((log().len(), root.join("data.db").is_file()), (starts, true));
    }
    // The settings are saved, Settings -> Plugins is opened, PUNI starts anew: it is still on.
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    assert_eq!(call(&mgr, "mcp_diary_echo", json!({ "text": "still on" })).await.unwrap(), "still on");
    assert!(punibot_core::plugins::discover(&ws)[0].enabled && punibot_core::plugins::mcp_servers(&ws).contains_key("diary"));

    call(&mgr, "mcp_diary_crash", json!({})).await.unwrap_err();
    std::fs::write(root.join("run.cmd"), script.replace("started", "changed")).unwrap();
    let refused = call(&mgr, "mcp_diary_echo", json!({ "text": "again" })).await.unwrap_err();
    assert!(refused.contains("diary") && log() == ["started"; 3], "{refused} {:?}", log());
    assert!(mgr.snapshot().await[0].changed);
    // Put back as it was approved, it runs again.
    std::fs::write(root.join("run.cmd"), &script).unwrap();
    mgr.reconnect("diary").await;
    let (st, err) = status(&mgr, "diary").await;
    assert_eq!(st, ServerStatus::Connected, "{err:?}");
}

// ---------------------------------------------------------------------------
// Real servers (network, npx): cargo test -p punibot-core --test mcp -- --ignored --nocapture

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn live_public_servers() {
    home();
    let cfg = config(json!({
        "learn": { "url": "https://learn.microsoft.com/api/mcp" },
        "everything": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-everything"] },
        "notion": { "type": "streamableHttp", "url": "https://mcp.notion.com/mcp", "auth": "oauth" }
    }));
    let mgr = Arc::new(McpRuntimeManager::new());
    mgr.sync_from_config(&reqwest::Client::new(), &cfg).await;
    for v in mgr.snapshot().await {
        println!("{} [{}] {:?} {:?} tools={}", v.name, v.transport, v.status, v.error, v.tools.len());
        for (n, _) in v.tools.iter().take(12) {
            println!("    {n}");
        }
    }
    let names = tool_names(&mgr).await;
    let learn = names.iter().find(|n| n.starts_with("mcp_learn_") && n.contains("search")).expect("learn search tool").clone();
    let out = call(&mgr, &learn, json!({ "query": "Rust on Windows" })).await.unwrap();
    println!("learn: {}", out.chars().take(200).collect::<String>());
    assert_eq!(call(&mgr, "mcp_everything_echo", json!({ "message": "hi" })).await.unwrap(), "Echo: hi");
    if let Some(r) = names.iter().find(|n| n.starts_with("mcp_everything_resource_")) {
        println!("resource {r}: {}", call(&mgr, r, json!({})).await.unwrap().chars().take(120).collect::<String>());
    }
    if let Some(p) = names.iter().find(|n| n.starts_with("mcp_everything_prompt_")) {
        println!("prompt {p}: {:?}", call(&mgr, p, json!({})).await.map(|s| s.chars().take(120).collect::<String>()));
    }
    assert_eq!(status(&mgr, "notion").await.0, ServerStatus::AuthorizationRequired);
    let seen = Arc::new(Mutex::new(String::new()));
    let s2 = seen.clone();
    let flow = mgr.sign_in("notion", move |url| *s2.lock().unwrap() = url.to_string());
    let _ = tokio::time::timeout(Duration::from_secs(20), flow).await;
    let url = seen.lock().unwrap().clone();
    println!("notion authorize URL: {}", url.split('?').next().unwrap_or(""));
    assert!(url.contains("code_challenge_method=S256") && url.contains("client_id="), "{url}");
}
