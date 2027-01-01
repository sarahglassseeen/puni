//! End-to-end tests for `punibot_core::remote` over real TLS, WSS, and UDP.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::local_session_key;
use punibot_core::remote;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{watch, Notify};
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, DigitallySignedStruct, SignatureScheme};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug)]
struct PinVerifier {
    expected_fp: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = remote::tls::sha256_hex(end_entity.as_ref());
        if got.eq_ignore_ascii_case(&self.expected_fp) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!("fingerprint mismatch: expected {}, got {got}", self.expected_fp)))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_connector(expected_fp: &str) -> TlsConnector {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinVerifier {
        expected_fp: expected_fp.to_string(),
        provider: provider.clone(),
    });
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
}

async fn https_req(
    port: u16,
    fp: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let conn = tls_connector(fp);
    let sni = ServerName::try_from("localhost").unwrap();
    let mut tls = conn.connect(sni, tcp).await.unwrap();
    let body_bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body_bytes.len()
    );
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    tls.write_all(req.as_bytes()).await.unwrap();
    if !body_bytes.is_empty() {
        tls.write_all(&body_bytes).await.unwrap();
    }
    tls.flush().await.unwrap();
    let mut raw = Vec::new();
    let _ = tls.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, resp_body) = text.split_once("\r\n\r\n").expect(&format!("bad HTTP resp: {text}"));
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let json: Value = serde_json::from_str(resp_body).unwrap_or_else(|_| json!({ "raw": resp_body }));
    (status, json)
}

async fn connect_wss(
    port: u16,
    fp: &str,
    token: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let conn = tls_connector(fp);
    let sni = ServerName::try_from("localhost").unwrap();
    let tls = conn.connect(sni, tcp).await.unwrap();
    let mut req = format!("wss://127.0.0.1:{port}/api/v1/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
    let (ws, _) = tokio_tungstenite::client_async(req, tls).await.unwrap();
    ws
}

fn sse(chunk: Value) -> String {
    format!("data: {chunk}\n\n")
}

async fn fake_openai_gated(calls: Arc<AtomicUsize>, release: Arc<Notify>, reached: Arc<Notify>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let calls = calls.clone();
            let release = release.clone();
            let reached = reached.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        while buf.len() < pos + 4 + len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        break;
                    }
                }
                let _ = calls.fetch_add(1, Ordering::SeqCst);
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes()).await;
                async fn write_chunk(sock: &mut TcpStream, s: String) {
                    let frame = format!("{:x}\r\n{s}\r\n", s.len());
                    let _ = sock.write_all(frame.as_bytes()).await;
                    let _ = sock.flush().await;
                }
                write_chunk(&mut sock, sse(json!({"choices":[{"delta":{"reasoning_content":"Thinking..."}}]}))).await;
                write_chunk(&mut sock, sse(json!({"choices":[{"delta":{"content":"Hello "}}]}))).await;
                reached.notify_waiters();
                let _ = tokio::time::timeout(Duration::from_secs(5), release.notified()).await;
                write_chunk(&mut sock, sse(json!({"choices":[{"delta":{"content":"Remote!"}}]}))).await;
                write_chunk(&mut sock, sse(json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4}}))).await;
                write_chunk(&mut sock, "data: [DONE]\n\n".to_string()).await;
                let _ = sock.write_all(b"0\r\n\r\n").await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

async fn udp_probe(port: u16, sid: &str) -> Option<Value> {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let msg = json!({ "magic": "PUNI_DISCOVER_V1", "sid": sid }).to_string();
    sock.send_to(msg.as_bytes(), ("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_millis(350), sock.recv_from(&mut buf)).await.ok()?.ok()?;
    serde_json::from_slice(&buf[..n]).ok()
}

/// Sends `raw` as it is over TLS and returns the status and body of the answer.
async fn https_raw(port: u16, fp: &str, raw: &[u8]) -> (u16, String) {
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut tls = tls_connector(fp).connect(ServerName::try_from("localhost").unwrap(), tcp).await.unwrap();
    tls.write_all(raw).await.unwrap();
    tls.flush().await.unwrap();
    let mut out = Vec::new();
    let _ = tls.read_to_end(&mut out).await;
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    (status, body.to_string())
}

/// The server and what it knows of phones belong to the whole program, so the
/// tests take turns.
static TURNS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// PUNI with Remote on, on a data folder of its own.
struct Lab {
    root: std::path::PathBuf,
    state: Arc<AppState>,
    port: u16,
    fp: String,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl Lab {
    async fn start(mut cfg: Config) -> Self {
        let turn = TURNS.lock().await;
        let root = std::env::temp_dir().join(format!("puni-remote-lab-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        std::env::set_var("PUNIBOT_HOME", &root);
        std::env::set_var("DAOZAI_DATA_DIR", root.join("daozai"));
        cfg.agents.defaults.auto_title = false;
        cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
        let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
        let mut lab = Self { root, state, port: 0, fp: String::new(), _turn: turn };
        // (What a test that failed has left behind.)
        lab.set(false, 0).await;
        lab.set(true, 0).await;
        lab
    }

    /// Switches Remote on or off as Settings do; `port` 0 takes a free one.
    async fn set(&mut self, enabled: bool, port: u16) {
        remote::Settings { enabled, port, discoverable: false, device_name: "Lab PC".into() }.write(&mut *self.state.config.write().await);
        remote::sync(&self.state).await;
        let st = remote::status();
        assert_eq!(st.running, enabled, "{:?}", st.error);
        (self.port, self.fp) = (st.port, st.fingerprint);
    }

    async fn ask(&self, method: &str, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
        https_req(self.port, &self.fp, method, path, Some(token), body.as_ref()).await
    }

    /// A paired phone: (device id, token).
    async fn pair(&self) -> (String, String) {
        let code = remote::ensure_pairing_code().unwrap().code;
        let (status, paired) = https_req(self.port, &self.fp, "POST", "/api/v1/pair", None, Some(&json!({ "code": code, "device_name": "Pixel", "device_model": "9" }))).await;
        assert_eq!(status, 200, "{paired}");
        (paired["device_id"].as_str().unwrap().to_string(), paired["token"].as_str().unwrap().to_string())
    }

    /// A chat that is in the database: (chat id, path of its session).
    async fn chat(&self) -> (String, String) {
        let id = punibot_core::sessions::new_chat(&self.state, None).await;
        let key = local_session_key(&id);
        self.state.db.lock().unwrap().ensure_session(&key, None, None).unwrap();
        (id, format!("/api/v1/sessions/{}", urlencoding::encode(&key)))
    }

    async fn end(mut self) {
        self.set(false, 0).await;
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn a_stranger_cannot_end_puni_with_a_request() {
    let lab = Lab::start(Config::default()).await;
    // Sizes that come out small again when what is there already is added to them.
    for size in ["ffffffffffffffff", "fffffffffffffffe", "7fffffffffffffff"] {
        let raw = format!("POST /api/v1/pair HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n{size}\r\nx");
        let (status, body) = https_raw(lab.port, &lab.fp, raw.as_bytes()).await;
        assert_eq!(status, 413, "{size}: {body}");
        let (status, ping) = https_req(lab.port, &lab.fp, "GET", "/api/v1/ping", None, None).await;
        assert_eq!((status, &ping["ok"]), (200, &json!(true)));
    }
    // A pairing request sent in chunks works.
    let code = remote::ensure_pairing_code().unwrap().code;
    let body = json!({ "code": code, "device_name": "Pixel", "device_model": "9" }).to_string();
    let raw = format!("POST /api/v1/pair HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
    let (status, body) = https_raw(lab.port, &lab.fp, raw.as_bytes()).await;
    assert_eq!(status, 200, "{body}");
    lab.end().await;
}

#[tokio::test]
async fn a_stranger_is_turned_away_before_his_body_is_read() {
    let lab = Lab::start(Config::default()).await;
    let (_, token) = lab.pair().await;
    // Nobody waits for the body of a request that is refused anyway (the test
    // would hang here for half a minute).
    let limit = Duration::from_secs(15);
    for head in [
        "POST /api/v1/state HTTP/1.1\r\nHost: x\r\nContent-Length: 2000000\r\n\r\n",
        "POST /x HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n",
        "PATCH /api/v1/sessions/websocket%3Ax HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer nonsense\r\nContent-Length: 100\r\n\r\n{\"title\":",
    ] {
        let (status, body) = tokio::time::timeout(limit, https_raw(lab.port, &lab.fp, head.as_bytes())).await.expect(head);
        assert_eq!(status, 401, "{head}: {body}");
    }
    // Pairing takes a few names, not megabytes.
    let raw = "POST /api/v1/pair HTTP/1.1\r\nHost: x\r\nContent-Length: 100000\r\n\r\n";
    assert_eq!(tokio::time::timeout(limit, https_raw(lab.port, &lab.fp, raw.as_bytes())).await.unwrap().0, 413);

    // Many connections that say nothing do not keep a phone out.
    let mut idle = Vec::new();
    for _ in 0..64 {
        let tcp = TcpStream::connect(("127.0.0.1", lab.port)).await.unwrap();
        idle.push(tls_connector(&lab.fp).connect(ServerName::try_from("localhost").unwrap(), tcp).await.unwrap());
    }
    let (status, _) = tokio::time::timeout(limit, lab.ask("GET", "/api/v1/state", &token, None)).await.unwrap();
    assert_eq!(status, 200);
    // The oldest had to go.
    let mut one = [0u8; 1];
    let first = tokio::time::timeout(limit, idle[0].read(&mut one)).await.expect("the first idle connection was closed");
    assert!(!matches!(first, Ok(n) if n > 0), "{first:?}");
    drop(idle);
    lab.end().await;
}

type Phone = tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

/// The next message of the server that `wanted` takes.
async fn next_where(ws: &mut Phone, wanted: impl Fn(&Value) -> bool) -> Value {
    let search = async {
        loop {
            let m = ws.next().await.expect("the socket is open").unwrap();
            let Message::Text(text) = m else { continue };
            let v: Value = serde_json::from_str(text.as_str()).unwrap();
            if wanted(&v) {
                return v;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), search).await.expect("the message came")
}

fn is_event(v: &Value, chat: &str, event: &str) -> bool {
    v["type"] == "bus" && v["chat_id"] == chat && v["payload"]["event"] == event
}

/// Everything the server says until it closes the socket: (types of its
/// messages, code of the close).
async fn until_closed(ws: &mut Phone) -> (Vec<Value>, Option<u16>) {
    let mut said = Vec::new();
    let read = async {
        while let Some(Ok(m)) = ws.next().await {
            match m {
                Message::Text(text) => said.push(serde_json::from_str::<Value>(text.as_str()).unwrap()),
                Message::Close(frame) => return frame.map(|f| u16::from(f.code)),
                _ => {}
            }
        }
        None
    };
    let code = tokio::time::timeout(Duration::from_secs(30), read).await.expect("the socket was closed");
    said.retain(|v| v["type"] != "bus" && v["type"] != "hello");
    (said, code)
}

/// A turn that seems to run in a chat: messages wait in its queue.
async fn at_work(state: &AppState, chat: &str) {
    let turn = punibot_core::state::ActiveTurn { turn_id: "turn-1".into(), started_at: 0.0, cancel: watch::channel(false).0 };
    state.active_turns.write().await.insert(chat.to_string(), turn);
}

#[tokio::test]
async fn a_phone_keeps_its_pairing_when_remote_is_switched_off_or_moves() {
    let mut lab = Lab::start(Config::default()).await;
    let (device, token) = lab.pair().await;

    let mut ws = connect_wss(lab.port, &lab.fp, &token).await;
    lab.set(false, 0).await;
    assert_eq!(until_closed(&mut ws).await, (vec![], Some(1001)));
    lab.set(true, 0).await;
    assert_eq!(lab.ask("GET", "/api/v1/state", &token, None).await.0, 200);

    // Another port: the phone hears which.
    let mut ws = connect_wss(lab.port, &lab.fp, &token).await;
    let free = std::net::TcpListener::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
    lab.set(true, free).await;
    assert_eq!(lab.port, free);
    assert_eq!(until_closed(&mut ws).await, (vec![json!({ "type": "moved", "port": free })], Some(1001)));
    assert_eq!(lab.ask("GET", "/api/v1/state", &token, None).await.0, 200);

    // A new certificate: now it has to pair again, and hears so.
    let mut ws = connect_wss(lab.port, &lab.fp, &token).await;
    let hello = next_where(&mut ws, |v| v["type"] == "hello").await;
    assert_eq!(hello["device_id"], device.as_str());
    remote::regenerate_cert(&lab.state).await.unwrap();
    assert_eq!(until_closed(&mut ws).await, (vec![json!({ "type": "revoked" })], Some(1008)));
    lab.end().await;
}

#[tokio::test]
async fn a_command_from_the_phone_says_what_it_did() {
    let lab = Lab::start(Config::default()).await;
    let (_, token) = lab.pair().await;
    let (chat, session) = lab.chat().await;
    let mut ws = connect_wss(lab.port, &lab.fp, &token).await;
    let send = format!("{session}/send");

    let (status, done) = lab.ask("POST", &send, &token, Some(json!({ "text": "/status", "message_id": "m1" }))).await;
    assert_eq!((status, done), (200, json!({ "status": "command" })));
    let reply = next_where(&mut ws, |v| is_event(v, &chat, "message")).await;
    assert_eq!(reply["payload"]["side_channel"], true);
    assert!(!reply["payload"]["text"].as_str().unwrap().is_empty());

    // One that takes its time is answered before it is done.
    let (chat_id, mut other) = (chat.clone(), connect_wss(lab.port, &lab.fp, &token).await);
    let said = tokio::spawn(async move {
        let reply = next_where(&mut other, |v| is_event(v, &chat_id, "message")).await;
        (reply, std::time::Instant::now())
    });
    let (status, done) = lab.ask("POST", &send, &token, Some(json!({ "text": "!ping -n 5 127.0.0.1", "message_id": "m2" }))).await;
    let answered = std::time::Instant::now();
    assert_eq!((status, done), (200, json!({ "status": "command" })));
    let (reply, at) = said.await.unwrap();
    assert!(at > answered, "the answer came before the command was done");
    assert!(reply["payload"]["text"].as_str().unwrap().contains("127.0.0.1"), "{reply}");
    lab.end().await;
}

#[tokio::test]
async fn what_is_written_on_a_permission_reaches_the_chat() {
    let lab = Lab::start(Config::default()).await;
    let (_, token) = lab.pair().await;
    let (chat, _) = lab.chat().await;
    at_work(&lab.state, &chat).await;
    for (decision, words) in [("once", "only the build folder"), ("session", "but not today"), ("deny", "!dir is what I meant")] {
        let (_stop, cancel) = watch::channel(false);
        let (state, id, key) = (lab.state.clone(), chat.clone(), local_session_key(&chat));
        let asked = tokio::spawn(async move {
            let args = json!({ "path": "demo.txt", "content": "abc" });
            punibot_core::coding::approval::ask(&state, &id, &key, "write_file", &args, "", &[], cancel).await
        });
        let waiting = loop {
            match punibot_core::coding::approval::pending(&chat).pop() {
                Some(w) => break w.id,
                None => tokio::task::yield_now().await,
            }
        };
        let (status, res) = lab.ask("POST", &format!("/api/v1/approvals/{waiting}"), &token, Some(json!({ "decision": decision, "feedback": words }))).await;
        assert_eq!((status, &res["ok"]), (200, &json!(true)), "{decision}");
        assert_eq!(asked.await.unwrap().is_ok(), decision != "deny");
        // As it was written: "!dir" is no command here.
        let queued = punibot_core::sessions::queued(&lab.state, &chat);
        assert_eq!(queued.last().map(|(_, text)| text.as_str()), Some(words));
    }
    // Nobody waits any more: nothing is said, and nothing is claimed.
    let (status, res) = lab.ask("POST", "/api/v1/approvals/gone", &token, Some(json!({ "decision": "once", "feedback": "x" }))).await;
    assert_eq!((status, &res["ok"]), (200, &json!(false)));
    assert_eq!(punibot_core::sessions::queued(&lab.state, &chat).len(), 3);
    lab.end().await;
}

#[tokio::test]
async fn a_message_sent_twice_is_taken_once() {
    let lab = Lab::start(Config::default()).await;
    let (_, token) = lab.pair().await;
    let (chat, session) = lab.chat().await;
    at_work(&lab.state, &chat).await;
    let send = format!("{session}/send");
    let texts = || punibot_core::sessions::queued(&lab.state, &chat).into_iter().map(|(_, text)| text).collect::<Vec<_>>();
    for _ in 0..2 {
        let (status, done) = lab.ask("POST", &send, &token, Some(json!({ "text": "publish it", "message_id": "a" }))).await;
        assert_eq!((status, done), (200, json!({ "status": "queued" })));
        assert_eq!(texts(), ["publish it"]);
    }
    // The same words again, meant so; and an app that gives no ids.
    for body in [json!({ "text": "publish it", "message_id": "b" }), json!({ "text": "publish it" })] {
        lab.ask("POST", &send, &token, Some(body)).await;
    }
    assert_eq!(texts().len(), 3);
    lab.end().await;
}

#[tokio::test]
async fn a_loaded_chat_says_up_to_which_event_it_was_read() {
    let lab = Lab::start(Config::default()).await;
    let (_, token) = lab.pair().await;
    let (chat, session) = lab.chat().await;
    at_work(&lab.state, &chat).await;
    let mut ws = connect_wss(lab.port, &lab.fp, &token).await;
    next_where(&mut ws, |v| v["type"] == "hello").await;

    let say = |event: Value| {
        let (state, chat) = (lab.state.clone(), chat.clone());
        async move { state.send_to_chat(&chat, &event).await }
    };
    let mut last = 0;
    for n in 1..=5 {
        say(json!({ "event": "delta", "stream_id": "s1", "text": format!("w{n} ") })).await;
    }
    let mut seen = Vec::new();
    while seen.len() < 5 {
        let v = next_where(&mut ws, |v| v["type"] == "bus").await;
        let seq = v["seq"].as_u64().unwrap();
        assert!(last == 0 || seq == last + 1, "{last} -> {seq}");
        last = seq;
        if is_event(&v, &chat, "delta") {
            seen.push(seq);
        }
    }
    let history = format!("{session}/history");
    let (_, read) = lab.ask("GET", &history, &token, None).await;
    let at = read["seq"].as_u64().unwrap();
    assert!(at >= last, "{at} < {last}");
    assert_eq!(read["live_stream"]["text"], "w1 w2 w3 w4 w5 ");
    assert_eq!(read["running"], true);
    assert_eq!(read["older"], false, "all of the chat is in it");
    // What comes later has a higher number, so it is laid over what was read.
    say(json!({ "event": "delta", "stream_id": "s1", "text": "w6" })).await;
    let next = next_where(&mut ws, |v| is_event(v, &chat, "delta") && v["payload"]["text"] == "w6").await;
    assert!(next["seq"].as_u64().unwrap() > at);

    // The end of the turn is written down; that it runs is taken back a moment later.
    let end = json!({ "event": "turn_end", "outcome": "completed", "turn_id": "turn-1", "turn_seq": 9 });
    lab.state.db.lock().unwrap().append_thread_event(&local_session_key(&chat), Some("turn-1"), 9, &end, 1).unwrap();
    let (_, read) = lab.ask("GET", &history, &token, None).await;
    assert_eq!(read["running"], false);
    lab.end().await;
}

#[tokio::test]
async fn a_plan_nobody_decided_on_can_be_started_later() {
    let (release, reached) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    release.notify_one();
    let lab = Lab::start(with_model(fake_openai_gated(Arc::new(AtomicUsize::new(0)), release, reached).await)).await;
    let (_, token) = lab.pair().await;
    let (chat, session) = lab.chat().await;
    let key = local_session_key(&chat);
    punibot_core::plan_mode::set(&lab.state, &key, true);

    // The turn is stopped while the plan waits.
    let (stop, cancel) = watch::channel(false);
    let (state, id) = (lab.state.clone(), chat.clone());
    let presented = tokio::spawn(async move { punibot_core::plan_mode::present(&state, &id, &json!({ "title": "Ship it", "plan": "1. Build" }), cancel).await });
    while punibot_core::plan_mode::pending(&chat).is_empty() {
        tokio::task::yield_now().await;
    }
    stop.send(true).unwrap();
    assert!(presented.await.unwrap().is_err());

    let (_, read) = lab.ask("GET", &format!("{session}/history"), &token, None).await;
    let plan = &read["pending"]["plans"][0];
    assert_eq!((&plan["title"], &plan["plan"], &plan["chat_id"]), (&json!("Ship it"), &json!("1. Build"), &json!(chat)));
    let decide = format!("/api/v1/plans/{}", plan["id"].as_str().unwrap());

    // Of a plan that is not there nothing is claimed.
    assert_eq!(lab.ask("POST", "/api/v1/plans/other", &token, Some(json!({ "decision": "start", "chat_id": chat }))).await.0, 409);
    assert!(punibot_core::plan_mode::is_on(&lab.state, &key));

    let mut ws = connect_wss(lab.port, &lab.fp, &token).await;
    next_where(&mut ws, |v| v["type"] == "hello").await;
    let (status, res) = lab.ask("POST", &decide, &token, Some(json!({ "decision": "start_asking", "remarks": "be careful", "chat_id": chat }))).await;
    assert_eq!((status, &res["ok"]), (200, &json!(true)));
    let said = next_where(&mut ws, |v| is_event(v, &chat, "user_message")).await;
    let said = said["payload"]["text"].as_str().unwrap();
    assert!(said.contains("Ship it") && said.contains("be careful"), "{said}");
    next_where(&mut ws, |v| is_event(v, &chat, "turn_end")).await;
    assert!(!punibot_core::plan_mode::is_on(&lab.state, &key));
    assert_eq!(punibot_core::plan_mode::approval_mode(&lab.state, &key, "auto"), "ask");

    // It is decided now.
    let (_, read) = lab.ask("GET", &format!("{session}/history"), &token, None).await;
    assert_eq!(read["pending"]["plans"], json!([]));
    assert_eq!(lab.ask("POST", &decide, &token, Some(json!({ "decision": "start", "chat_id": chat }))).await.0, 409);
    lab.end().await;
}

/// One model on a fake server.
fn with_model(api_base: String) -> Config {
    let mut cfg = Config::default();
    cfg.agents.defaults.provider = "local_fake".into();
    cfg.agents.defaults.model = "fake-gpt".into();
    let preset = punibot_core::config::ModelPresetConfig { model: "fake-gpt".into(), provider: "local_fake".into(), ..Default::default() };
    cfg.agents.defaults.model_presets.insert("fast".into(), preset);
    cfg.agents.defaults.model_preset = Some("fast".into());
    let provider = ProviderConfig { api_key: Some("sk-fake".into()), api_base: Some(api_base), ..Default::default() };
    cfg.providers.insert("local_fake".into(), provider);
    cfg
}

#[tokio::test]
async fn remote_server_end_to_end() {
    let _turn = TURNS.lock().await;
    let root = std::env::temp_dir().join(format!("puni-remote-e2e-{}", uuid::Uuid::new_v4().simple()));
    let ws_dir = root.join("workspace");
    let sub_a = ws_dir.join("alpha");
    let sub_b = ws_dir.join("Beta");
    std::fs::create_dir_all(&sub_a).unwrap();
    std::fs::create_dir_all(&sub_b).unwrap();
    std::env::set_var("PUNIBOT_HOME", &root);
    std::env::set_var("DAOZAI_DATA_DIR", root.join("daozai"));

    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let reached = Arc::new(Notify::new());
    let api_base = fake_openai_gated(calls, release.clone(), reached.clone()).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws_dir.to_string_lossy().to_string();
    cfg.agents.defaults.provider = "local_fake".into();
    cfg.agents.defaults.model = "fake-gpt".into();
    cfg.agents.defaults.model_presets.insert(
        "fast".into(),
        punibot_core::config::ModelPresetConfig {
            model: "fake-gpt".into(),
            provider: "local_fake".into(),
            ..Default::default()
        },
    );
    cfg.agents.defaults.model_preset = Some("fast".into());
    cfg.providers.insert(
        "local_fake".into(),
        ProviderConfig {
            api_key: Some("sk-fake".into()),
            api_base: Some(api_base),
            ..Default::default()
        },
    );
    remote::Settings {
        enabled: true,
        port: 0,
        discoverable: true,
        device_name: "Lab PC".into(),
    }
    .write(&mut cfg);

    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg, db);
    remote::sync(&state).await;

    let st = remote::status();
    assert!(st.running, "server should be running: {:?}", st.error);
    assert!(st.port > 0);
    assert_eq!(st.fingerprint.len(), 64);
    assert_eq!(st.server_name, "Lab PC");
    let port = st.port;
    let fp = st.fingerprint.clone();
    let sid = st.server_id.clone();

    // 1. Cert persistence + fingerprint match.
    let server_json = root.join("remote").join("server.json");
    assert!(server_json.is_file());
    let reloaded = remote::tls::load_or_create().unwrap();
    assert_eq!(reloaded.server_id, sid);
    assert_eq!(reloaded.fingerprint, fp);

    // 2. Wrong fingerprint rejected over TLS.
    let bad_conn = tls_connector(&"0".repeat(64));
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    assert!(bad_conn.connect(ServerName::try_from("localhost").unwrap(), tcp).await.is_err());

    // 3. UDP discovery probe/reply.
    let reply_any = udp_probe(port, "").await.expect("expected UDP reply for empty sid");
    assert_eq!(reply_any["magic"], "PUNI_HERE_V1");
    assert_eq!(reply_any["sid"], sid);
    assert_eq!(reply_any["name"], "Lab PC");
    assert_eq!(reply_any["port"], port);
    assert_eq!(reply_any["fp"], fp);
    assert!(reply_any["ips"].is_array());
    assert!(udp_probe(port, &sid).await.is_some());
    assert!(udp_probe(port, "wrong-sid").await.is_none());

    // Turn discoverable off and confirm probe is ignored, then restore.
    {
        let mut cfg = state.config.write().await;
        remote::Settings {
            enabled: true,
            port: 0,
            discoverable: false,
            device_name: "Lab PC".into(),
        }
        .write(&mut cfg);
    }
    remote::sync(&state).await;
    assert!(udp_probe(port, "").await.is_none());
    {
        let mut cfg = state.config.write().await;
        remote::Settings {
            enabled: true,
            port: 0,
            discoverable: true,
            device_name: "Lab PC".into(),
        }
        .write(&mut cfg);
    }
    remote::sync(&state).await;

    // 4. Ping & 401 unauthorized checks.
    let (status, ping) = https_req(port, &fp, "GET", "/api/v1/ping", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["server_id"], sid);
    assert_eq!(ping["protocol"], 1);

    let (status, unauth) = https_req(port, &fp, "GET", "/api/v1/state", None, None).await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"], "unauthorized");

    // WS without auth should fail with 401.
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let tls = tls_connector(&fp).connect(ServerName::try_from("localhost").unwrap(), tcp).await.unwrap();
    let req = format!("wss://127.0.0.1:{port}/api/v1/ws").into_client_request().unwrap();
    let ws_err = tokio_tungstenite::client_async(req, tls).await.unwrap_err();
    assert!(ws_err.to_string().contains("401"), "expected 401 on unauth WS: {ws_err}");

    // 5. Pairing happy, wrong, single-use, regenerate invalidates old, token hashed on disk.
    let pc = remote::ensure_pairing_code().expect("pairing code");
    assert_eq!(pc.code.len(), 32);
    assert!(pc.uri.starts_with(&format!("puni://pair?v=1&sid={sid}&n=Lab%20PC&p={port}&h=")));
    assert!(pc.uri.contains(&format!("&fp={fp}&c={}", pc.code)));
    assert!(pc.remaining_secs() > 0);

    let (s_bad, _) = https_req(port, &fp, "POST", "/api/v1/pair", None, Some(&json!({"code":"WRONG","device_name":"Bad","device_model":"X"}))).await;
    assert_eq!(s_bad, 401);

    let (s_ok, paired) = https_req(port, &fp, "POST", "/api/v1/pair", None, Some(&json!({"code": pc.code,"device_name":"Pixel","device_model":"Pixel 9"}))).await;
    assert_eq!(s_ok, 200);
    let dev_id = paired["device_id"].as_str().unwrap().to_string();
    let token = paired["token"].as_str().unwrap().to_string();
    assert!(!dev_id.is_empty() && !token.is_empty());

    let devices_raw = std::fs::read_to_string(root.join("remote").join("devices.json")).unwrap();
    assert!(!devices_raw.contains(&token), "plaintext token must not be stored on disk");

    // Reuse same code fails.
    let (s_reuse, _) = https_req(port, &fp, "POST", "/api/v1/pair", None, Some(&json!({"code": pc.code,"device_name":"Dup","device_model":"X"}))).await;
    assert_eq!(s_reuse, 401);

    // Regenerate invalidates old code.
    let pc2 = remote::regenerate_pairing_code().unwrap();
    assert_ne!(pc2.code, pc.code);
    let (s_old, _) = https_req(port, &fp, "POST", "/api/v1/pair", None, Some(&json!({"code": pc.code,"device_name":"Old","device_model":"X"}))).await;
    assert_eq!(s_old, 401);

    // 6. Authenticated REST CRUD + /fs/dirs.
    let (s_state, st_json) = https_req(port, &fp, "GET", "/api/v1/state", Some(&token), None).await;
    assert_eq!(s_state, 200);
    assert_eq!(st_json["server"]["server_id"], sid);
    assert!(!st_json["commands"].as_array().unwrap().is_empty());
    assert_eq!(st_json["models"][0]["name"], "fast");

    let (s_create, created) = https_req(port, &fp, "POST", "/api/v1/sessions", Some(&token), Some(&json!({"project_path": ws_dir.to_string_lossy()}))).await;
    assert_eq!(s_create, 200);
    let key = created["key"].as_str().unwrap().to_string();
    let chat_id = created["chat_id"].as_str().unwrap().to_string();
    let enc_key = urlencoding::encode(&key).into_owned();
    // Ensure session row exists so list/archive/search see it cleanly.
    state.db.lock().unwrap().ensure_session(&key, None, None).unwrap();

    let (s_patch, _) = https_req(
        port,
        &fp,
        "PATCH",
        &format!("/api/v1/sessions/{enc_key}"),
        Some(&token),
        Some(&json!({"title":"RemoteTitle","pinned":true,"archived":true,"effort":"high","plan_mode":true,"approval_mode":"smart"})),
    )
    .await;
    assert_eq!(s_patch, 200);
    let (s_arch, arch_list) = https_req(port, &fp, "GET", "/api/v1/sessions?archived=true&q=RemoteTitle", Some(&token), None).await;
    assert_eq!(s_arch, 200);
    assert_eq!(arch_list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(arch_list["sessions"][0]["pinned"], true);
    assert_eq!(arch_list["sessions"][0]["title"], "RemoteTitle");

    let _ = https_req(
        port,
        &fp,
        "PATCH",
        &format!("/api/v1/sessions/{enc_key}"),
        Some(&token),
        Some(&json!({"archived":false,"plan_mode":false,"approval_mode":"auto"})),
    )
    .await;

    let (s_dirs_root, drives) = https_req(port, &fp, "GET", "/api/v1/fs/dirs", Some(&token), None).await;
    assert_eq!(s_dirs_root, 200);
    assert!(!drives["entries"].as_array().unwrap().is_empty());

    let enc_ws = urlencoding::encode(&ws_dir.to_string_lossy()).into_owned();
    let (s_dirs, dirs) = https_req(port, &fp, "GET", &format!("/api/v1/fs/dirs?path={enc_ws}"), Some(&token), None).await;
    assert_eq!(s_dirs, 200);
    let names: Vec<&str> = dirs["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["alpha", "Beta"]);

    // Disposable session delete.
    let (_, temp_created) = https_req(port, &fp, "POST", "/api/v1/sessions", Some(&token), Some(&json!({}))).await;
    let temp_key = temp_created["key"].as_str().unwrap();
    state.db.lock().unwrap().ensure_session(temp_key, None, None).unwrap();
    let (s_del, _) = https_req(port, &fp, "DELETE", &format!("/api/v1/sessions/{}", urlencoding::encode(temp_key)), Some(&token), None).await;
    assert_eq!(s_del, 200);

    // 7. WSS + E2E turn + live_stream mid-turn.
    let mut ws = connect_wss(port, &fp, &token).await;
    let hello_raw = ws.next().await.unwrap().unwrap();
    let hello: Value = serde_json::from_str(hello_raw.into_text().unwrap().as_str()).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["device_id"], dev_id);
    assert_eq!(hello["server_id"], sid);

    ws.send(Message::Text(json!({"type":"ping","ts":123456}).to_string().into())).await.unwrap();
    let pong_msg = loop {
        let m = tokio::time::timeout(Duration::from_secs(2), ws.next()).await.unwrap().unwrap().unwrap();
        let v: Value = serde_json::from_str(m.into_text().unwrap().as_str()).unwrap();
        if v["type"] == "pong" {
            break v;
        }
    };
    assert_eq!(pong_msg["ts"], 123456);

    let (s_send, send_res) = https_req(port, &fp, "POST", &format!("/api/v1/sessions/{enc_key}/send"), Some(&token), Some(&json!({"text":"Hi"}))).await;
    assert_eq!(s_send, 200);
    assert_eq!(send_res["status"], "turn");

    tokio::time::timeout(Duration::from_secs(5), reached.notified()).await.expect("fake OpenAI stream started");
    // Give the live stream tracker a moment to process broadcast deltas.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (s_hist_mid, hist_mid) = https_req(port, &fp, "GET", &format!("/api/v1/sessions/{enc_key}/history"), Some(&token), None).await;
    assert_eq!(s_hist_mid, 200);
    assert_eq!(hist_mid["running"], true);
    let ls = &hist_mid["live_stream"];
    assert!(!ls.is_null(), "expected live_stream mid-turn: {hist_mid}");
    assert!(ls["text"].as_str().unwrap_or("").contains("Hello"), "live_stream text: {ls}");
    assert!(ls["reasoning"].as_str().unwrap_or("").contains("Thinking"), "live_stream reasoning: {ls}");

    release.notify_waiters();

    let (mut saw_delta, mut saw_stream_end, mut saw_turn_end) = (false, false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_delta && saw_stream_end && saw_turn_end) {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
        let v: Value = serde_json::from_str(m.into_text().unwrap().as_str()).unwrap();
        if v["type"] == "bus" && v["chat_id"] == chat_id {
            match v["payload"]["event"].as_str() {
                Some("delta") => saw_delta = true,
                Some("stream_end") => saw_stream_end = true,
                Some("turn_end") => saw_turn_end = true,
                _ => {}
            }
        }
    }
    assert!(saw_delta && saw_stream_end && saw_turn_end, "delta={saw_delta} stream_end={saw_stream_end} turn_end={saw_turn_end}");

    tokio::time::sleep(Duration::from_millis(50)).await;
    let (_, hist_end) = https_req(port, &fp, "GET", &format!("/api/v1/sessions/{enc_key}/history"), Some(&token), None).await;
    assert_eq!(hist_end["running"], false);
    assert!(hist_end["live_stream"].is_null());

    // 8. Approval, AskUser, PlanMode remote resolution.
    // 8a. Approval (and verify WSS enrichment with `remember` & `detail`!).
    let (_tx_a, cancel_a) = watch::channel(false);
    let (st_a, c_a, k_a) = (state.clone(), chat_id.clone(), local_session_key(&chat_id));
    let approval_task = tokio::spawn(async move {
        punibot_core::coding::approval::ask(
            &st_a,
            &c_a,
            &k_a,
            "write_file",
            &json!({"path":"demo.txt","content":"abc"}),
            "asks before each file change",
            &[punibot_core::coding::approval::FILES.to_string()],
            cancel_a,
        )
        .await
    });
    while punibot_core::coding::approval::pending(&chat_id).is_empty() {
        tokio::task::yield_now().await;
    }
    let appr_ws = loop {
        let m = tokio::time::timeout(Duration::from_secs(2), ws.next()).await.unwrap().unwrap().unwrap();
        let v: Value = serde_json::from_str(m.into_text().unwrap().as_str()).unwrap();
        if v["type"] == "bus" && v["payload"]["event"] == "approval_request" {
            break v;
        }
    };
    assert_eq!(appr_ws["payload"]["remember"], punibot_core::coding::approval::FILES);
    assert_eq!(appr_ws["payload"]["detail"], "+abc");
    let appr_id = appr_ws["payload"]["id"].as_str().unwrap().to_string();

    let (_, st_pending) = https_req(port, &fp, "GET", "/api/v1/state", Some(&token), None).await;
    assert_eq!(st_pending["pending"]["approvals"][0]["id"], appr_id);

    let (s_ap, ap_res) = https_req(
        port,
        &fp,
        "POST",
        &format!("/api/v1/approvals/{appr_id}"),
        Some(&token),
        Some(&json!({"decision":"deny","feedback":"Please skip demo.txt"})),
    )
    .await;
    assert_eq!(s_ap, 200);
    assert_eq!(ap_res["ok"], true);
    assert!(approval_task.await.unwrap().is_err());

    // Wait briefly so the feedback turn ends cleanly.
    release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let _ = https_req(port, &fp, "POST", &format!("/api/v1/sessions/{enc_key}/stop"), Some(&token), None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 8b. AskUser.
    let (_tx_q, cancel_q) = watch::channel(false);
    let (st_q, c_q) = (state.clone(), chat_id.clone());
    let q_task = tokio::spawn(async move {
        punibot_core::ask_user::run(
            &st_q,
            &c_q,
            &json!({"questions":[{"header":"DB","question":"Which DB?","options":[{"label":"SQLite (Recommended)","description":"Simple"},{"label":"Postgres","description":"Server"}]}]}),
            cancel_q,
        )
        .await
    });
    while punibot_core::ask_user::pending(&chat_id).is_empty() {
        tokio::task::yield_now().await;
    }
    let q_id = punibot_core::ask_user::pending(&chat_id)[0].id.clone();
    let (_, st_q_json) = https_req(port, &fp, "GET", "/api/v1/state", Some(&token), None).await;
    assert_eq!(st_q_json["pending"]["questions"][0]["id"], q_id);
    let (s_q, q_res) = https_req(
        port,
        &fp,
        "POST",
        &format!("/api/v1/questions/{q_id}"),
        Some(&token),
        Some(&json!({"answers":[{"options":[1],"own_words":"v16"}],"dismiss":false})),
    )
    .await;
    assert_eq!(s_q, 200);
    assert_eq!(q_res["ok"], true);
    let q_out = q_task.await.unwrap().unwrap();
    assert!(q_out.contains("Postgres") && q_out.contains("v16"), "{q_out}");

    // 8c. PlanMode.
    punibot_core::plan_mode::set(&state, &key, true);
    let (_tx_p, cancel_p) = watch::channel(false);
    let (st_p, c_p) = (state.clone(), chat_id.clone());
    let p_task = tokio::spawn(async move {
        punibot_core::plan_mode::present(
            &st_p,
            &c_p,
            &json!({"title":"Ship Remote","plan":"1. Build\n2. Verify"}),
            cancel_p,
        )
        .await
    });
    while punibot_core::plan_mode::pending(&chat_id).is_empty() {
        tokio::task::yield_now().await;
    }
    let p_id = punibot_core::plan_mode::pending(&chat_id)[0].id.clone();
    let (_, st_p_json) = https_req(port, &fp, "GET", "/api/v1/state", Some(&token), None).await;
    assert_eq!(st_p_json["pending"]["plans"][0]["id"], p_id);
    let (s_p, p_res) = https_req(
        port,
        &fp,
        "POST",
        &format!("/api/v1/plans/{p_id}"),
        Some(&token),
        Some(&json!({"decision":"start_asking","remarks":"be careful"})),
    )
    .await;
    assert_eq!(s_p, 200);
    assert_eq!(p_res["ok"], true);
    let p_out = p_task.await.unwrap().unwrap();
    assert!(p_out.contains("accepted the plan") && p_out.contains("be careful"), "{p_out}");
    assert!(!punibot_core::plan_mode::is_on(&state, &key));
    assert_eq!(punibot_core::plan_mode::approval_mode(&state, &key, "auto"), "ask");

    // 9. Device revocation sends {"type":"revoked"}, closes WS, and invalidates token.
    assert_eq!(remote::revoke_device(&state, &dev_id), remote::Revocation::Done);
    let mut saw_revoked = false;
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
        match msg {
            Message::Text(t) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    if v["type"] == "revoked" {
                        saw_revoked = true;
                        break;
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    assert!(saw_revoked, "expected {{\"type\":\"revoked\"}} frame on WS");
    let (s_after_revoke, _) = https_req(port, &fp, "GET", "/api/v1/state", Some(&token), None).await;
    assert_eq!(s_after_revoke, 401);

    // 10. Unpair endpoint revokes calling device and closes WS.
    let (_, paired2) = https_req(port, &fp, "POST", "/api/v1/pair", None, Some(&json!({"code": pc2.code,"device_name":"Phone2","device_model":"S25"}))).await;
    let tok2 = paired2["token"].as_str().unwrap().to_string();
    let mut ws2 = connect_wss(port, &fp, &tok2).await;
    let _ = ws2.next().await; // hello
    let (s_unpair, unpair_res) = https_req(port, &fp, "POST", "/api/v1/unpair", Some(&tok2), None).await;
    assert_eq!(s_unpair, 200);
    assert_eq!(unpair_res["ok"], true);
    let mut saw_revoked2 = false;
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(2), ws2.next()).await {
        if let Message::Text(t) = msg {
            if serde_json::from_str::<Value>(t.as_str()).ok().and_then(|v| v["type"].as_str().map(str::to_string)).as_deref() == Some("revoked") {
                saw_revoked2 = true;
                break;
            }
        }
    }
    assert!(saw_revoked2);
    let (s_after_unpair, _) = https_req(port, &fp, "GET", "/api/v1/state", Some(&tok2), None).await;
    assert_eq!(s_after_unpair, 401);

    // 11. Pair rate limit (>10/min/IP -> 429).
    let mut saw_429 = false;
    for _ in 0..12 {
        let (st_code, _) = https_req(port, &fp, "POST", "/api/v1/pair", None, Some(&json!({"code":"bad","device_name":"X","device_model":"Y"}))).await;
        if st_code == 429 {
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "expected 429 after >10 pair attempts/min/IP");

    // 12. Cert regeneration updates fingerprint, clears devices, and stays reachable.
    let old_fp = fp.clone();
    remote::regenerate_cert(&state).await.unwrap();
    let st_new = remote::status();
    assert!(st_new.running);
    assert_ne!(st_new.fingerprint, old_fp);
    assert!(remote::devices().is_empty());
    let (s_ping_new, _) = https_req(st_new.port, &st_new.fingerprint, "GET", "/api/v1/ping", None, None).await;
    assert_eq!(s_ping_new, 200);

    // Shutdown cleanly.
    {
        let mut cfg = state.config.write().await;
        remote::Settings {
            enabled: false,
            port: 0,
            discoverable: false,
            device_name: "Lab PC".into(),
        }
        .write(&mut cfg);
    }
    remote::sync(&state).await;
    assert!(!remote::status().running);
    let _ = std::fs::remove_dir_all(&root);
}
