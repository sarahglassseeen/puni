//! The MS Teams driver: signed Bot Framework activities posted to its
//! listener, replies checked on a fake Bot Framework (OpenID keys, token
//! endpoint, connector) and a fake OpenAI server.

use base64::Engine;
use punibot_core::channels::{register_driver, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static HOME: Once = Once::new();

fn init_home() {
    HOME.call_once(|| {
        let dir = std::env::temp_dir().join(format!("punibot-teams-home-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        register_driver(Arc::new(punibot_channels::msteams::Factory));
    });
}

struct Req {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(sock: &mut TcpStream) -> Option<Req> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let mut lines = head.lines();
            let mut first = lines.next().unwrap_or("").split(' ');
            let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
            let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
            let len = headers.get("content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
            while buf.len() < pos + 4 + len {
                let n = sock.read(&mut tmp).await.ok()?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return Some(Req { method, path, headers, body: buf[pos + 4..].to_vec() });
        }
    }
}

async fn respond(sock: &mut TcpStream, status: u16, body: &str) {
    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
    let _ = sock.shutdown().await;
}

async fn fake_openai() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                if read_request(&mut sock).await.is_none() {
                    return;
                }
                let mut body = String::new();
                for c in [
                    json!({"choices": [{"delta": {"content": "pong"}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}),
                ] {
                    body.push_str(&format!("data: {c}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn key() -> ring::signature::RsaKeyPair {
    ring::signature::RsaKeyPair::from_pkcs8(include_bytes!("../src/msteams/test_key.pk8")).unwrap()
}

fn jwks() -> Value {
    let comp: ring::signature::RsaPublicKeyComponents<Vec<u8>> = key().public().into();
    json!({ "keys": [{ "kty": "RSA", "kid": "test-kid", "n": b64(&comp.n), "e": b64(&comp.e) }] })
}

fn sign(claims: &Value) -> String {
    let k = key();
    let input = format!("{}.{}", b64(json!({ "alg": "RS256", "kid": "test-kid", "typ": "JWT" }).to_string().as_bytes()), b64(claims.to_string().as_bytes()));
    let mut sig = vec![0u8; k.public().modulus_len()];
    k.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut sig).unwrap();
    format!("{input}.{}", b64(&sig))
}

#[derive(Clone)]
struct FakeBf {
    base: String,
    /// (path, authorization, body) of connector calls.
    sent: Arc<Mutex<Vec<(String, String, Value)>>>,
    token_requests: Arc<Mutex<Vec<String>>>,
}

impl FakeBf {
    fn sent(&self) -> Vec<(String, String, Value)> {
        self.sent.lock().unwrap().clone()
    }
}

async fn fake_botframework() -> FakeBf {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let fake = FakeBf { base: base.clone(), sent: Default::default(), token_requests: Default::default() };
    let f = fake.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (f, base) = (f.clone(), base.clone());
            tokio::spawn(async move {
                let Some(r) = read_request(&mut sock).await else { return };
                let reply = match (r.method.as_str(), r.path.as_str()) {
                    ("GET", "/openid") => json!({ "issuer": "https://api.botframework.com", "jwks_uri": format!("{base}/keys") }),
                    ("GET", "/keys") => jwks(),
                    ("POST", "/token") => {
                        let form = String::from_utf8_lossy(&r.body).to_string();
                        f.token_requests.lock().unwrap().push(form.clone());
                        if !form.contains("client_secret=good-secret") {
                            return respond(&mut sock, 401, r#"{"error":"invalid_client","error_description":"AADSTS7000215: Invalid client secret provided."}"#).await;
                        }
                        json!({ "access_token": "bf-token", "expires_in": 3600, "token_type": "Bearer" })
                    }
                    ("POST", p) if p.starts_with("/v3/conversations/") => {
                        let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
                        f.sent.lock().unwrap().push((p.to_string(), r.headers.get("authorization").cloned().unwrap_or_default(), body));
                        json!({ "id": "out-1" })
                    }
                    _ => return respond(&mut sock, 404, "{}").await,
                };
                respond(&mut sock, 200, &reply.to_string()).await;
            });
        }
    });
    fake
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

async fn start(secret: &str, port: u16) -> (Arc<AppState>, FakeBf) {
    init_home();
    let fake = fake_botframework().await;
    let api = fake_openai().await;
    let root = std::env::temp_dir().join(format!("punibot-teams-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(api), api_key: Some("test".into()), ..Default::default() });
    cfg.channels.insert(
        "msteams".into(),
        json!({
            "enabled": true, "appId": "app-id", "appPassword": secret, "host": "127.0.0.1", "port": port,
            "allowFrom": ["aad-user-1"], "openIdConfigUrl": format!("{}/openid", fake.base), "tokenUrl": format!("{}/token", fake.base),
            "allowInsecureServiceUrl": true, "trustedServiceUrlHosts": ["127.0.0.1"],
        }),
    );
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    state.channels.sync_channel(&state, &cfg, "msteams").await;
    (state, fake)
}

async fn wait_state(state: &AppState, want: ChannelState) -> punibot_core::channels::ChannelStatus {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let st = state.channels.status("msteams").await;
        if st.state == want {
            return st;
        }
        assert!(tokio::time::Instant::now() < deadline, "channel not {want:?}: {st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for<T>(what: &str, mut pred: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = pred() {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn activity(fake: &FakeBf, sender: &str, conv: &str, id: &str, text: &str) -> Value {
    json!({
        "type": "message", "id": id, "serviceUrl": format!("{}/", fake.base), "text": text,
        "from": { "id": format!("29:{sender}"), "aadObjectId": sender, "name": "Alice" },
        "recipient": { "id": "28:bot", "name": "punibot" },
        "conversation": { "id": conv, "conversationType": "personal" },
        "channelData": { "tenant": { "id": "tenant-1" } },
    })
}

async fn post(port: u16, body: &Value, token: Option<String>) -> u16 {
    let mut req = reqwest::Client::new().post(format!("http://127.0.0.1:{port}/api/messages")).json(body);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send().await.unwrap().status().as_u16()
}

fn claims(fake: &FakeBf, aud: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({ "iss": "https://api.botframework.com", "aud": aud, "exp": now + 600, "nbf": now - 5, "serviceurl": format!("{}/", fake.base) })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_dm_gets_a_threaded_reply_and_bad_tokens_are_rejected() {
    let port = free_port();
    let (state, fake) = start("good-secret", port).await;
    let st = wait_state(&state, ChannelState::Running).await;
    assert!(st.detail.unwrap_or_default().contains("app-id"));

    // No token, wrong audience, forged signature: 401 and nothing happens.
    let a = activity(&fake, "aad-user-1", "conv-123", "activity-0", "hello");
    assert_eq!(post(port, &a, None).await, 401);
    assert_eq!(post(port, &a, Some(sign(&claims(&fake, "other-app")))).await, 401);
    let good = sign(&claims(&fake, "app-id"));
    let forged = format!("{}x", &good[..good.len() - 1]);
    assert_eq!(post(port, &a, Some(forged)).await, 401);
    let mut mismatch = claims(&fake, "app-id");
    mismatch["serviceurl"] = json!("https://smba.trafficmanager.net/amer/");
    assert_eq!(post(port, &a, Some(sign(&mismatch))).await, 401);

    // A valid activity with a mention gets a reply in the thread.
    let a = activity(&fake, "aad-user-1", "conv-123", "activity-1", "<at>punibot</at> hello");
    assert_eq!(post(port, &a, Some(sign(&claims(&fake, "app-id")))).await, 200);
    let (path, auth, body) = wait_for("reply", || fake.sent().into_iter().find(|(_, _, b)| b["type"] == "message")).await;
    assert_eq!(path, "/v3/conversations/conv-123/activities/activity-1");
    assert_eq!(auth, "Bearer bf-token");
    assert_eq!(body["text"], "pong");
    assert_eq!(body["replyToId"], "activity-1");
    assert!(fake.sent().iter().any(|(p, _, b)| b["type"] == "typing" && p == "/v3/conversations/conv-123/activities"), "{:?}", fake.sent());
    assert!(fake.token_requests.lock().unwrap()[0].contains("scope=https%3A%2F%2Fapi.botframework.com%2F.default"));

    // The conversation reference is kept for proactive messages.
    let refs: Value = serde_json::from_slice(&std::fs::read(punibot_core::config::data_dir().join("msteams/conversations.json")).unwrap()).unwrap();
    assert_eq!(refs["conv-123"]["tenant_id"], "tenant-1");
    let sent = punibot_core::channels::send_outbound(&state, "msteams", "conv-123", "proactive hi", &[], &[]).await.unwrap();
    assert!(sent.contains("msteams:conv-123"));
    wait_for("proactive", || fake.sent().into_iter().find(|(_, _, b)| b["text"] == "proactive hi")).await;

    // It takes no files: the words go, and whoever sent them hears it.
    let file = [std::path::PathBuf::from("C:/secret place/report.pdf")];
    let before = fake.sent().len();
    let e = punibot_core::channels::send_outbound(&state, "msteams", "conv-123", "the report", &file, &[]).await.unwrap_err();
    assert_eq!(e, "The message went out, but without report.pdf (PUNI cannot send files to Teams)");
    let sent = fake.sent();
    assert_eq!((sent.len() - before, &sent.last().unwrap().2["text"]), (1, &json!("the report")));
    let e = punibot_core::channels::send_outbound(&state, "msteams", "conv-123", "", &file, &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: report.pdf (") && fake.sent().len() == before + 1, "{e}");

    // A stranger in a DM gets a pairing code; a group chat is ignored.
    let a = activity(&fake, "aad-stranger", "conv-999", "activity-2", "hi");
    assert_eq!(post(port, &a, Some(sign(&claims(&fake, "app-id")))).await, 200);
    let (path, _, body) = wait_for("pairing", || fake.sent().into_iter().find(|(p, _, _)| p.contains("conv-999"))).await;
    assert!(body["text"].as_str().unwrap().contains("pairing code"), "{body}");
    assert!(path.ends_with("/activities/activity-2"));
    let mut g = activity(&fake, "aad-user-1", "conv-group", "activity-3", "hi all");
    g["conversation"]["conversationType"] = json!("groupChat");
    assert_eq!(post(port, &g, Some(sign(&claims(&fake, "app-id")))).await, 200);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(!fake.sent().iter().any(|(p, _, _)| p.contains("conv-group")));
    let refs: Value = serde_json::from_slice(&std::fs::read(punibot_core::config::data_dir().join("msteams/conversations.json")).unwrap()).unwrap();
    assert!(refs.get("conv-999").is_none(), "refs are stored only for allowed senders");

    // Stopping the channel frees the port.
    state.channels.stop_all().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
        assert!(tokio::time::Instant::now() < deadline, "port still in use after stop");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_credentials_fail_the_channel() {
    let (state, _fake) = start("bad-secret", free_port()).await;
    let st = wait_state(&state, ChannelState::Failed).await;
    let err = st.error.unwrap_or_default();
    assert!(err.contains("Invalid client secret"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn port_in_use_fails_the_channel() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (state, _fake) = start("good-secret", taken.local_addr().unwrap().port()).await;
    let st = wait_state(&state, ChannelState::Failed).await;
    assert!(st.error.unwrap_or_default().contains("Cannot listen"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_gets_a_bot_token() {
    init_home();
    let fake = fake_botframework().await;
    let db = DbStore::open(&std::env::temp_dir().join(format!("punibot-teams-v-{}.sqlite3", uuid::Uuid::new_v4().simple()))).unwrap();
    let state = AppState::new(Config::default(), db);
    let section = |secret: &str| json!({ "appId": "app-id", "appPassword": secret, "tokenUrl": format!("{}/token", fake.base) }).as_object().unwrap().clone();
    let f = punibot_channels::msteams::Factory;
    use punibot_core::channels::{ChannelContext, ChannelFactory};
    let ok = f.verify(&ChannelContext::new(state.clone(), "msteams", section("good-secret"), &Config::default())).await.unwrap();
    assert!(ok.contains("app-id"));
    let err = f.verify(&ChannelContext::new(state, "msteams", section("nope"), &Config::default())).await.unwrap_err();
    assert!(err.contains("rejected"), "{err}");
}
