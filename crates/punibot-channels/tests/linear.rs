//! The Linear driver: signed webhooks posted to its listener, Agent
//! Activities checked on a fake Linear API (GraphQL + OAuth token), answers
//! from a fake OpenAI server; and the OAuth install through `login`.

use punibot_channels::linear::state::{Installation, Store};
use punibot_core::channels::{register_driver, ChannelContext, ChannelFactory, ChannelState, Login, LoginStep};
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
        let dir = std::env::temp_dir().join(format!("punibot-linear-home-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        register_driver(Arc::new(punibot_channels::linear::Factory));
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

async fn fake_openai(asked: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let asked = asked.clone();
            tokio::spawn(async move {
                let Some(r) = read_request(&mut sock).await else { return };
                asked.lock().unwrap().push(String::from_utf8_lossy(&r.body).to_string());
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

#[derive(Clone, Default)]
struct FakeLinear {
    base: String,
    /// (authorization, activity input)
    activities: Arc<Mutex<Vec<(String, Value)>>>,
    /// Form bodies sent to /oauth/token.
    tokens: Arc<Mutex<Vec<String>>>,
    member_lookups: Arc<Mutex<Vec<Value>>>,
}

impl FakeLinear {
    fn activities(&self) -> Vec<(String, Value)> {
        self.activities.lock().unwrap().clone()
    }
    fn bodies(&self, session: &str) -> Vec<(String, Value)> {
        self.activities().into_iter().filter(|(_, i)| i["agentSessionId"] == session).collect()
    }
}

async fn fake_linear() -> FakeLinear {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = FakeLinear { base: format!("http://{}", listener.local_addr().unwrap()), ..Default::default() };
    let f = fake.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let f = f.clone();
            tokio::spawn(async move {
                let Some(r) = read_request(&mut sock).await else { return };
                let auth = r.headers.get("authorization").cloned().unwrap_or_default();
                let reply = match (r.method.as_str(), r.path.as_str()) {
                    ("POST", "/oauth/token") => {
                        let form = String::from_utf8_lossy(&r.body).to_string();
                        f.tokens.lock().unwrap().push(form.clone());
                        let access = if form.contains("grant_type=refresh_token") { "access-2" } else { "access-new" };
                        json!({ "access_token": access, "refresh_token": "refresh-2", "expires_in": 86400, "scope": "read write app:mentionable app:assignable" })
                    }
                    ("POST", "/graphql") => {
                        let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
                        let q = body["query"].as_str().unwrap_or("");
                        let vars = &body["variables"];
                        if q.contains("viewer") {
                            json!({ "data": { "viewer": { "id": "app-user-2", "organization": { "id": "org-2", "name": "Second" } } } })
                        } else if q.contains("teams(") {
                            json!({ "data": { "teams": { "nodes": [{ "id": "team-1", "name": "Team" }], "pageInfo": { "hasNextPage": false, "endCursor": null } } } })
                        } else if q.contains("team(id") {
                            f.member_lookups.lock().unwrap().push(vars.clone());
                            let user = vars.pointer("/filter/id/eq").and_then(Value::as_str).unwrap_or("");
                            let nodes = if user == "user-1" || user == "user-2" { json!([{ "id": user, "name": "An Nguyen", "active": true, "app": false }]) } else { json!([]) };
                            json!({ "data": { "team": { "members": { "nodes": nodes, "pageInfo": { "hasNextPage": false, "endCursor": null } } } } })
                        } else if q.contains("agentActivityCreate") {
                            f.activities.lock().unwrap().push((auth, vars["input"].clone()));
                            json!({ "data": { "agentActivityCreate": { "success": true, "agentActivity": { "id": "a" } } } })
                        } else {
                            json!({ "errors": [{ "message": "unknown query" }] })
                        }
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

fn section(fake: &FakeLinear, port: u16) -> Value {
    json!({
        "enabled": true, "clientId": "client-id", "clientSecret": "client-secret", "webhookSigningSecret": "webhook-secret",
        "publicBaseUrl": "https://bot.example.com", "host": "127.0.0.1", "port": port, "allowFrom": ["user-1"],
        "apiBaseUrl": fake.base,
    })
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn agent_event(session: &str, action: &str, user: &str, body: &str) -> Value {
    let activity = if action == "prompted" { json!({ "id": "act-1", "agentSessionId": session, "content": { "type": "prompt", "body": body }, "userId": user }) } else { Value::Null };
    json!({
        "type": "AgentSessionEvent", "action": action, "oauthClientId": "client-id", "organizationId": "org-1",
        "webhookTimestamp": (now() * 1000.0) as i64, "promptContext": if action == "created" { json!(body) } else { Value::Null },
        "agentActivity": activity,
        "agentSession": { "id": session, "organizationId": "org-1", "creatorId": user, "issueId": "issue-1", "commentId": "comment-1" },
    })
}

async fn post_webhook(port: u16, payload: &Value, secret: &str, delivery: &str) -> u16 {
    let raw = payload.to_string();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes()), raw.as_bytes());
    let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/linear/webhook"))
        .header("Content-Type", "application/json")
        .header("Linear-Signature", hex)
        .header("Linear-Delivery", delivery)
        .body(raw)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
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

/// Linear sends the browser back to `port` with this answer to the sign-in at `url`.
async fn browser(port: u16, url: &str, answer: &str) -> (u16, String) {
    let state = url.split(['?', '&']).find_map(|kv| kv.strip_prefix("state=")).unwrap();
    let page = reqwest::get(format!("http://127.0.0.1:{port}/linear/oauth/callback?state={state}&{answer}")).await.unwrap();
    (page.status().as_u16(), page.text().await.unwrap())
}

fn app_state(cfg: &Config) -> Arc<AppState> {
    let root = std::env::temp_dir().join(format!("punibot-linear-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).unwrap();
    AppState::new(cfg.clone(), DbStore::open(&root.join("sessions.sqlite3")).unwrap())
}

/// One test drives the running channel (the webhook queue in
/// `<data>/linear/state.json` is shared by everything in this process).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhooks_become_agent_activities() {
    init_home();
    let fake = fake_linear().await;
    let asked: Arc<Mutex<Vec<String>>> = Default::default();
    let api = fake_openai(asked.clone()).await;
    let port = free_port();
    let ws = std::env::temp_dir().join(format!("punibot-linear-ws-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.agents.defaults.auto_title = false;
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(api), api_key: Some("test".into()), ..Default::default() });
    cfg.channels.insert("linear".into(), section(&fake, port));
    let state = app_state(&cfg);

    // Without a connected workspace the channel refuses to start.
    state.channels.sync_channel(&state, &cfg, "linear").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let st = state.channels.status("linear").await;
        if st.state == ChannelState::Failed {
            assert!(st.error.unwrap_or_default().contains("Connect at least one Linear workspace"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // An installed workspace whose token has expired (refreshed on first use).
    let store = Store::new(Store::default_path());
    store
        .save_installation(
            Installation {
                organization_id: "org-1".into(),
                oauth_client_id: "client-id".into(),
                app_user_id: "app-user-1".into(),
                access_token: "access-old".into(),
                refresh_token: "refresh-1".into(),
                expires_at: now() - 10.0,
                scope: ["read", "write", "app:mentionable", "app:assignable"].map(String::from).to_vec(),
                organization_name: "Example".into(),
                authorized_at: 0.0,
            },
            true,
        )
        .unwrap();
    let mut cfg2 = cfg.clone();
    cfg2.channels.get_mut("linear").unwrap()["showReasoning"] = json!(true); // a changed section restarts the channel
    state.channels.sync_channel(&state, &cfg2, "linear").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let st = state.channels.status("linear").await;
        if st.state == ChannelState::Running {
            assert!(st.detail.unwrap_or_default().contains("https://bot.example.com/linear/webhook"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Signing in once more while the channel runs: that is who hears the browser.
    let login = Login::default();
    let task = {
        let (login, ctx) = (login.clone(), ChannelContext::new(state.clone(), "linear", section(&fake, port).as_object().unwrap().clone(), &cfg2));
        tokio::spawn(async move { punibot_channels::linear::Factory.login(&ctx, login).await })
    };
    let url = wait_for("authorize url", || match login.step() {
        LoginStep::OpenUrl { url, .. } => Some(url),
        _ => None,
    })
    .await;
    let (status, page) = browser(port, &url, "error=access_denied").await;
    assert!(status == 200 && page.contains("Authorization not completed"), "{status} {page}");
    assert_eq!(task.await.unwrap().unwrap_err(), "Linear authorization was cancelled.");

    // Bad signature, stale timestamp, other app: rejected.
    let ev = agent_event("session-1", "created", "user-1", "please investigate this issue");
    assert_eq!(post_webhook(port, &ev, "wrong-secret", "d-bad").await, 401);
    let mut stale = ev.clone();
    stale["webhookTimestamp"] = json!(((now() - 120.0) * 1000.0) as i64);
    assert_eq!(post_webhook(port, &stale, "webhook-secret", "d-stale").await, 401);
    let mut other = ev.clone();
    other["oauthClientId"] = json!("other-client");
    assert_eq!(post_webhook(port, &other, "webhook-secret", "d-other").await, 403);
    let health = reqwest::get(format!("http://127.0.0.1:{port}/linear/health")).await.unwrap();
    assert_eq!(health.status().as_u16(), 200);

    // A mention: "Starting…" thought, then the answer as a response activity.
    assert_eq!(post_webhook(port, &ev, "webhook-secret", "d-1").await, 200);
    assert_eq!(post_webhook(port, &ev, "webhook-secret", "d-1").await, 200, "duplicates are acknowledged");
    let (auth, resp) = wait_for("response", || fake.bodies("session-1").into_iter().find(|(_, i)| i["content"]["type"] == "response")).await;
    assert_eq!(resp["content"]["body"], "pong");
    assert_eq!(auth, "Bearer access-2", "the expired token was refreshed");
    // Others read along under an issue: the model has to know who writes.
    let prompt = asked.lock().unwrap()[0].clone();
    assert!(prompt.contains("[from An Nguyen] "), "{prompt}");
    let started: Vec<_> = fake.bodies("session-1").into_iter().filter(|(_, i)| i["content"]["body"] == "Starting…").collect();
    assert_eq!(started.len(), 1, "duplicate delivery processed once");
    assert_eq!(started[0].1["ephemeral"], true);
    assert!(fake.tokens.lock().unwrap().iter().any(|f| f.contains("grant_type=refresh_token") && f.contains("refresh_token=refresh-1")));
    assert_eq!(store.installation("org-1").unwrap().access_token, "access-2");
    assert_eq!(fake.member_lookups.lock().unwrap()[0]["filter"]["id"]["eq"], "user-1");

    // A follow-up prompt in the same session.
    let follow = agent_event("session-1", "prompted", "user-1", "continue the work");
    assert_eq!(post_webhook(port, &follow, "webhook-secret", "d-2").await, 200);
    wait_for("second response", || (fake.bodies("session-1").into_iter().filter(|(_, i)| i["content"]["type"] == "response").count() >= 2).then_some(())).await;

    // A chat that was begun anew, or deleted in PUNI, knows nothing of the issue: it
    // is told with the next message, and not again with the one behind that.
    let key = "linear:org-1:session-1";
    let say = async |text: &str, id: &str| {
        wait_for("the end of the turn", || state.active_turns.try_read().ok().filter(|t| t.is_empty()).map(|_| ())).await;
        assert_eq!(post_webhook(port, &agent_event("session-1", "prompted", "user-1", text), "webhook-secret", id).await, 200);
    };
    let told = async |text: &str| {
        let prompt = wait_for(text, || asked.lock().unwrap().iter().find(|p| p.contains(text)).cloned()).await;
        prompt.matches("Current Linear issue").count()
    };
    assert_eq!(told("continue the work").await, 0, "its first event has told it");
    say("/new", "d-2a").await;
    wait_for("an empty chat", || (state.db.lock().unwrap().count_messages(key).unwrap() == 0).then_some(())).await;
    say("fix this bug", "d-2b").await;
    assert_eq!(told("fix this bug").await, 1);
    say("and test it", "d-2c").await;
    assert_eq!(told("and test it").await, 1);
    wait_for("the end of the turn", || state.active_turns.try_read().ok().filter(|t| t.is_empty()).map(|_| ())).await;
    punibot_core::sessions::delete(&state, key).await.unwrap();
    say("look once more", "d-2d").await;
    assert_eq!(told("look once more").await, 1);
    // (Five answers and the reply to `/new`.)
    wait_for("the last answer", || (fake.bodies("session-1").into_iter().filter(|(_, i)| i["content"]["type"] == "response").count() >= 6).then_some(())).await;

    // What PUNI sends there of its own accord (a file, a report) finds its way:
    // by the key of the session and by the id Linear has for it.
    for id in ["org-1:session-1", "session-1"] {
        punibot_core::channels::send_outbound(&state, "linear", id, &format!("to {id}"), &[], &[]).await.unwrap();
        assert!(fake.bodies("session-1").iter().any(|(_, i)| i["content"]["body"] == format!("to {id}")), "{id}");
    }

    // A file that cannot go (Linear refuses it here, the other one is not there):
    // the words are there, once, and whoever sent them hears it.
    let refused = ws.join("refused.pdf");
    std::fs::write(&refused, "x").unwrap();
    let files = [refused, ws.join("gone.pdf")];
    let (none, yes): (Vec<Vec<String>>, Vec<Vec<String>>) = (Vec::new(), vec![vec!["Yes".to_string()]]);
    for (text, buttons) in [("the report", &none), ("take it?", &yes)] {
        let e = punibot_core::channels::send_outbound(&state, "linear", "org-1:session-1", text, &files, buttons).await.unwrap_err();
        assert!(e.starts_with("The message went out, but without refused.pdf (") && e.contains("gone.pdf ("), "{e}");
        assert_eq!(fake.bodies("session-1").iter().filter(|(_, i)| i["content"]["body"] == text).count(), 1, "{text}");
    }
    let before = fake.bodies("session-1").len();
    let e = punibot_core::channels::send_outbound(&state, "linear", "org-1:session-1", "", &files, &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: refused.pdf (") && fake.bodies("session-1").len() == before, "{e}");

    // An unknown member gets a pairing code (no "Starting…", no turn).
    let stranger = agent_event("session-2", "created", "user-2", "hi");
    assert_eq!(post_webhook(port, &stranger, "webhook-secret", "d-3").await, 200);
    let (_, pairing) = wait_for("pairing", || fake.bodies("session-2").into_iter().find(|(_, i)| i["content"]["type"] == "response")).await;
    assert!(pairing["content"]["body"].as_str().unwrap().contains("pairing code"), "{pairing}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fake.bodies("session-2").len(), 1);

    // Our own activities are not echoed back.
    let own = agent_event("session-1", "prompted", "app-user-1", "my own answer");
    let before = fake.bodies("session-1").len();
    assert_eq!(post_webhook(port, &own, "webhook-secret", "d-4").await, 200);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(fake.bodies("session-1").len(), before);

    // A revocation older than the grant is ignored; a newer one removes it.
    let revoke = |at: &str, id: &str| {
        (json!({ "type": "OAuthApp", "action": "revoked", "oauthClientId": "client-id", "organizationId": "org-1", "createdAt": at, "webhookTimestamp": (now() * 1000.0) as i64 }), id.to_string())
    };
    let (old, id) = revoke("2020-01-01T00:00:00Z", "d-5");
    assert_eq!(post_webhook(port, &old, "webhook-secret", &id).await, 200);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(store.installation("org-1").is_some());
    let future = (chrono::Utc::now() + chrono::Duration::seconds(5)).to_rfc3339();
    let (new, id) = revoke(&future, "d-6");
    assert_eq!(post_webhook(port, &new, "webhook-secret", &id).await, 200);
    wait_for("revocation", || store.installation("org-1").is_none().then_some(())).await;

    state.channels.stop_all().await;
}

/// A sign-in begun anew listens itself once the one before has let go of the port,
/// also when the channel is switched on but has failed for want of a workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_second_sign_in_is_heard() {
    init_home();
    let fake = fake_linear().await;
    let port = free_port();
    let mut sec = section(&fake, port);
    sec["clientId"] = json!("client-without-workspace");
    let mut cfg = Config::default();
    cfg.channels.insert("linear".into(), sec.clone());
    let state = app_state(&cfg);
    state.channels.sync_channel(&state, &cfg, "linear").await;
    for _ in 0..400 {
        if state.channels.status("linear").await.state == ChannelState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(state.channels.status("linear").await.state, ChannelState::Failed);

    let click = || state.channels.start_login(&state, "linear", sec.as_object().unwrap().clone()).unwrap();
    let url = || match state.channels.login_step("linear") {
        Some(LoginStep::OpenUrl { url, .. }) => Some(url),
        _ => None,
    };
    let failed = || match state.channels.login_step("linear") {
        Some(LoginStep::Failed(e)) => Some(e),
        _ => None,
    };
    click();
    wait_for("the first address", url).await;
    click();
    let second = wait_for("the second address", url).await;
    // (Long enough for the first to be gone.)
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (status, page) = browser(port, &second, "error=access_denied").await;
    assert!(status == 200 && page.contains("Authorization not completed"), "{status} {page}");
    assert_eq!(wait_for("the end of the sign-in", failed).await, "Linear authorization was cancelled.");

    // Another program has the port: that is said, instead of waiting for nothing.
    let _taken = wait_for("the port", || std::net::TcpListener::bind(("127.0.0.1", port)).ok()).await;
    click();
    let why = wait_for("the reason", failed).await;
    assert!(why.starts_with("Cannot listen on 127.0.0.1:"), "{why}");
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_install_through_login() {
    init_home();
    let fake = fake_linear().await;
    let port = free_port();
    let state = app_state(&Config::default());
    let sec = section(&fake, port).as_object().unwrap().clone();
    let ctx = ChannelContext::new(state.clone(), "linear", sec, &Config::default());
    let login = Login::default();
    let task = {
        let (ctx, login) = (ctx.clone(), login.clone());
        tokio::spawn(async move { punibot_channels::linear::Factory.login(&ctx, login).await })
    };
    let url = wait_for("authorize url", || match login.step() {
        LoginStep::OpenUrl { url, .. } => Some(url),
        _ => None,
    })
    .await;
    assert!(url.starts_with("https://linear.app/oauth/authorize?"));
    let state_param = url.split(['?', '&']).find_map(|kv| kv.strip_prefix("state=")).unwrap().to_string();
    // A wrong state is refused; the real one completes the flow.
    let cb = |q: String| format!("http://127.0.0.1:{port}/linear/oauth/callback?{q}");
    assert_eq!(reqwest::get(cb("state=nope&code=x".into())).await.unwrap().status().as_u16(), 400);
    let page = reqwest::get(cb(format!("state={state_param}&code=the-code"))).await.unwrap();
    assert_eq!(page.status().as_u16(), 200);
    assert!(page.text().await.unwrap().contains("Authorization received"));
    let saved = tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
    assert!(saved.is_empty());
    assert!(matches!(login.step(), LoginStep::Done(m) if m.contains("Second")));
    let form = fake.tokens.lock().unwrap().iter().find(|f| f.contains("authorization_code")).cloned().unwrap();
    assert!(form.contains("code=the-code") && form.contains("code_verifier="));
    assert!(form.contains(&format!("redirect_uri={}", urlencoding::encode("https://bot.example.com/linear/oauth/callback"))));
    let inst = Store::new(Store::default_path()).installation("org-2").unwrap();
    assert_eq!((inst.app_user_id.as_str(), inst.access_token.as_str()), ("app-user-2", "access-new"));
    // The temporary listener is closed again.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
        assert!(tokio::time::Instant::now() < deadline, "callback listener still open");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
