//! Spoken replies (`tts.rs`) against a fake ElevenLabs: importing the web
//! session from an `eleven_tts.py`, the token exchange and its cache, a
//! refused token, PCM synthesis, voices, usage, quota errors, the API-key
//! path, the `text_to_speech` tool, and the voice note a spoken message carries.
//!
//! `cargo test -p punibot-core --test tts -- --ignored --nocapture` also runs a
//! live check with the script named by `PUNIBOT_TTS_SCRIPT` (one short line).

use punibot_core::commands::{self, UserInput};
use punibot_core::config::{Config, ProviderConfig, TtsConfig};
use punibot_core::db::DbStore;
use punibot_core::events::AgentEvent;
use punibot_core::state::AppState;
use punibot_core::tts;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct Req {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn form(&self, key: &str) -> Option<String> {
        String::from_utf8_lossy(&self.body).split('&').find_map(|kv| kv.strip_prefix(&format!("{key}=")).map(str::to_string))
    }
}

type Script = Arc<dyn Fn(&Req) -> (u16, &'static str, Vec<u8>) + Send + Sync>;

async fn fake_server(script: Script, log: Arc<Mutex<Vec<Req>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (script, log) = (script.clone(), log.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head, body_start, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let len = head
                            .lines()
                            .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        break (head, pos + 4, len);
                    }
                };
                while buf.len() < body_start + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let mut lines = head.lines();
                let first: Vec<&str> = lines.next().unwrap_or("").split(' ').collect();
                let target = first.get(1).copied().unwrap_or("/");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));
                let req = Req {
                    method: first.first().copied().unwrap_or("").to_string(),
                    path: path.to_string(),
                    query: query.to_string(),
                    headers: lines.filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))).collect(),
                    body: buf[body_start..(body_start + len).min(buf.len())].to_vec(),
                };
                log.lock().unwrap().push(req.clone());
                let (status, ctype, body) = script(&req);
                let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

fn scratch_home() -> std::path::PathBuf {
    static HOME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let h = std::env::temp_dir().join(format!("punibot-tts-home-{}", std::process::id()));
        std::fs::create_dir_all(&h).unwrap();
        std::env::set_var("PUNIBOT_HOME", &h);
        h
    })
    .clone()
}

/// A second of a 440 Hz tone as 24 kHz PCM.
fn tone() -> Vec<u8> {
    (0..24_000).flat_map(|i| (((i as f32 * 440.0 * std::f32::consts::TAU / 24_000.0).sin() * 8000.0) as i16).to_le_bytes()).collect()
}

#[tokio::test]
async fn elevenlabs_against_a_fake_server() {
    let home = scratch_home();
    let tokens = Arc::new(Mutex::new(0usize));
    let refused = Arc::new(Mutex::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    let (tokens2, refused2) = (tokens.clone(), refused.clone());
    let base = fake_server(
        Arc::new(move |r: &Req| match (r.method.as_str(), r.path.as_str()) {
            ("POST", "/token") => {
                // Session A (the first script, later rotated) and session B (a second account).
                if r.form("refresh_token").is_some_and(|t| t.starts_with("AMf-y")) {
                    return (200, "application/json", json!({"id_token": "id-B", "expires_in": 3600, "user_id": "uB"}).to_string().into_bytes());
                }
                let mut n = tokens2.lock().unwrap();
                *n += 1;
                // The second exchange rotates the refresh token.
                let refresh = if *n >= 2 { "AMf-rotated-0123456789012345678901234567890123456789" } else { "" };
                (200, "application/json", json!({"id_token": format!("id-A-{n}"), "expires_in": "3600", "refresh_token": refresh, "user_id": "uA"}).to_string().into_bytes())
            }
            ("POST", "/v1/text-to-dialogue/stream") => {
                let text = r.json()["inputs"][0]["text"].as_str().unwrap_or("").to_string();
                let bearer = r.header("authorization").unwrap_or("").to_string();
                if text == "A is out" && bearer.starts_with("Bearer id-A") {
                    return (401, "application/json", br#"{"detail":{"status":"quota_exceeded","message":"This request exceeds your quota of 10000."}}"#.to_vec());
                }
                if text == "quota please" {
                    return (401, "application/json", br#"{"detail":{"status":"quota_exceeded","message":"This request exceeds your quota of 10000."}}"#.to_vec());
                }
                if text == "refuse once" && !*refused2.lock().unwrap() {
                    *refused2.lock().unwrap() = true;
                    return (401, "application/json", br#"{"detail":{"status":"invalid_token","message":"expired"}}"#.to_vec());
                }
                if r.query.contains("mp3") {
                    return (200, "audio/mpeg", b"ID3fake-mp3-bytes".to_vec());
                }
                (200, "application/octet-stream", tone())
            }
            ("POST", p) if p.starts_with("/v1/text-to-speech/") => (200, "application/octet-stream", tone()),
            ("GET", "/v1/voices") => (
                200,
                "application/json",
                json!({"voices": [
                    {"voice_id": "v2", "name": "Zed", "category": "premade", "labels": {"gender": "male", "accent": "american"}},
                    {"voice_id": "v1", "name": "anna", "category": "cloned", "labels": {}}
                ]})
                .to_string()
                .into_bytes(),
            ),
            ("POST", "/v1/speech-to-text") => {
                let body = String::from_utf8_lossy(&r.body).to_string();
                let ok = r.header("content-type").is_some_and(|c| c.starts_with("multipart/form-data"))
                    && body.contains("name=\"model_id\"\r\n\r\nscribe_v2")
                    && body.contains("filename=\"voice.wav\"")
                    && body.contains("name=\"language_code\"\r\n\r\nvi")
                    && body.contains("RIFF");
                if ok {
                    (200, "application/json", json!({"text": " Hôm nay trời đẹp quá. ", "language_code": "vie"}).to_string().into_bytes())
                } else {
                    (400, "application/json", json!({"detail": {"message": "bad form"}}).to_string().into_bytes())
                }
            }
            ("GET", "/v1/user/subscription") => {
                // Session A has used its quota, B has not.
                let used = if r.header("authorization").is_some_and(|b| b.starts_with("Bearer id-A")) { 10_000 } else { 248 };
                (200, "application/json", json!({"tier": "free", "character_count": used, "character_limit": 10000, "next_character_count_reset_unix": 4102444800u64}).to_string().into_bytes())
            }
            _ => (404, "text/plain", b"not found".to_vec()),
        }),
        log.clone(),
    )
    .await;

    // Import from a script shaped like the user's eleven_tts.py.
    let dir = home.join("eleven_tts");
    std::fs::create_dir_all(&dir).unwrap();
    let refresh = format!("AMf-{}", "x".repeat(60));
    std::fs::write(
        dir.join("eleven_tts.py"),
        format!("CONFIG = {{\n    \"firebase_api_key\": \"AIza-test\",\n    \"refresh_token\": \"{refresh}\",\n    \"voice_id\": \"freya\",  # Freya\n    \"model_id\": \"eleven_v4_exp\",\n}}\n"),
    )
    .unwrap();
    assert!(tts::import_web_session(&dir.join("missing.py")).is_err());
    let imported = tts::import_web_session(&dir.join("eleven_tts.py")).unwrap();
    assert_eq!((imported.voice_id.as_str(), imported.model_id.as_str(), imported.source.as_str()), ("freya", "eleven_v4_exp", "eleven_tts.py"));
    assert!(tts::web_signed_in());

    let mut cfg = TtsConfig::default();
    cfg.extra.insert("apiBase".into(), json!(base));
    cfg.extra.insert("tokenUrl".into(), json!(format!("{base}/token")));
    assert!(tts::ready(&cfg));
    // config.json has no voice: the script's are used.
    assert_eq!(tts::voice_id(&cfg), "freya");
    assert_eq!(tts::model_id(&cfg), "eleven_v4_exp");

    let http = reqwest::Client::new();
    let mut streamed = 0usize;
    let n = tts::synthesize(&http, &cfg, "Xin chào bạn.", tts::Format::Pcm, |b| {
        streamed += b.len();
        true
    })
    .await
    .unwrap();
    assert_eq!(n, 48_000);
    assert_eq!(streamed, 48_000);
    {
        let l = log.lock().unwrap();
        let tok = l.iter().find(|r| r.path == "/token").unwrap();
        assert!(tok.query.contains("key=AIza-test"), "{}", tok.query);
        assert_eq!(tok.form("grant_type").as_deref(), Some("refresh_token"));
        assert_eq!(tok.form("refresh_token").as_deref(), Some(refresh.as_str()));
        assert_eq!(tok.header("origin"), Some("https://elevenlabs.io"));
        let tts_req = l.iter().find(|r| r.path == "/v1/text-to-dialogue/stream").unwrap();
        assert_eq!(tts_req.query, "output_format=pcm_24000");
        assert_eq!(tts_req.header("authorization"), Some("Bearer id-A-1"));
        let body = tts_req.json();
        assert_eq!(body["inputs"][0]["voice_id"], "freya");
        assert_eq!(body["model_id"], "eleven_v4_exp");
        assert_eq!(body["settings"]["similarity"], json!(0.75));
    }

    // The ID token is reused.
    tts::synthesize_bytes(&http, &cfg, "Lần hai.", tts::Format::Pcm).await.unwrap();
    assert_eq!(*tokens.lock().unwrap(), 1);

    // A refused token is exchanged again once, and a rotated refresh token is kept.
    tts::synthesize_bytes(&http, &cfg, "refuse once", tts::Format::Pcm).await.unwrap();
    assert_eq!(*tokens.lock().unwrap(), 2);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(home.join("auth").join("elevenlabs.json")).unwrap()).unwrap();
    assert!(saved["sessions"][0]["refreshToken"].as_str().unwrap().starts_with("AMf-rotated"));
    assert_eq!(saved["sessions"][0]["idToken"], "id-A-2");

    // Quota errors read as such (one session: nobody else to ask).
    let err = tts::synthesize_bytes(&http, &cfg, "quota please", tts::Format::Pcm).await.unwrap_err();
    assert!(err.contains("quota is used up") && err.contains("10000"), "{err}");
    assert!(tts::web_sessions()[0].exhausted_until > 0);
    // Characters left again: the session is used again.
    let all = tts::usage_all(&http, &cfg).await;
    assert_eq!(all.len(), 1);
    assert!(all[0].0.exhausted_until > 0, "A reports its quota as used");

    let voices = tts::list_voices(&http, &cfg).await.unwrap();
    assert_eq!(voices.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["anna", "Zed"]);
    assert_eq!(voices[1].description, "male, american");
    let usage = tts::usage(&http, &cfg).await.unwrap();
    assert_eq!((usage.tier.as_str(), usage.used, usage.limit), ("free", 10_000, 10_000));

    // Speech to text with Scribe.
    let wav = [b"RIFF".as_slice(), &[0u8; 40]].concat();
    let heard = tts::transcribe(&http, &cfg, wav, "voice.wav", "audio/wav", Some("vi")).await.unwrap();
    assert_eq!(heard, "Hôm nay trời đẹp quá.");

    // Fixed lines are cached.
    let before = log.lock().unwrap().len();
    let a = tts::cached_pcm(&http, &cfg, "Hehe, xoa đầu dễ chịu quá đi!").await.unwrap();
    let b = tts::cached_pcm(&http, &cfg, "Hehe, xoa đầu dễ chịu quá đi!").await.unwrap();
    assert_eq!(a, b);
    assert_eq!(log.lock().unwrap().len(), before + 1);
    assert!(tts::cache_file(&cfg, "Hehe, xoa đầu dễ chịu quá đi!").is_file());

    // The tool saves an MP3 inside the working folder.
    let ws = home.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let mut full = Config::default();
    full.tts = cfg.clone();
    let scope = punibot_core::state::WorkspaceScope::new(&ws.to_string_lossy(), true);
    let out = tts::tool(&http, &full, &scope, &json!({"text": "Chào buổi sáng.", "path": "audio/greeting"})).await.unwrap();
    assert!(out.contains("greeting.mp3"), "{out}");
    assert_eq!(std::fs::read(ws.join("audio").join("greeting.mp3")).unwrap(), b"ID3fake-mp3-bytes");
    assert!(tts::tool(&http, &full, &scope, &json!({"text": "x", "path": "../outside.mp3"})).await.is_err());

    // A second account: requests take turns, and one out of characters hands over to the other.
    let dir_b = home.join("eleven_tts_b");
    std::fs::create_dir_all(&dir_b).unwrap();
    std::fs::write(dir_b.join("eleven_auth.json"), format!("{{\"refresh_token\": \"AMf-{}\"}}", "y".repeat(60))).unwrap();
    let b = tts::import_web_session(&dir_b).unwrap();
    assert!(b.added && b.sessions == 2, "{b:?}");
    // Importing the same file again does not add a third.
    assert!(!tts::import_web_session(&dir_b).unwrap().added);
    let sessions = tts::web_sessions();
    assert_eq!(sessions.len(), 2);
    let a_id = sessions[0].id.clone();
    let used_bearer = |log: &Arc<Mutex<Vec<Req>>>| {
        log.lock().unwrap().iter().rev().find(|r| r.path == "/v1/text-to-dialogue/stream").and_then(|r| r.header("authorization").map(str::to_string)).unwrap()
    };
    // A worked again after its quota error (the calls above), so both count for calls at once.
    assert_eq!(tts::max_parallel(&cfg), 4);
    // The quota of each session: A used up (it waits for its reset), B fine.
    let all = tts::usage_all(&http, &cfg).await;
    assert_eq!(all.len(), 2);
    assert!(all[0].0.exhausted_until > 0);
    assert_eq!(all[1].0.exhausted_until, 0);
    assert_eq!(all[1].1.as_ref().unwrap().used, 248);
    // So B goes first, and only B counts.
    assert_eq!(tts::max_parallel(&cfg), 2);
    tts::synthesize_bytes(&http, &cfg, "Chào.", tts::Format::Pcm).await.unwrap();
    assert_eq!(used_bearer(&log), "Bearer id-B");
    // Remove A: B alone serves.
    assert!(tts::remove_web_session(&a_id));
    tts::synthesize_bytes(&http, &cfg, "Một.", tts::Format::Pcm).await.unwrap();
    assert_eq!(used_bearer(&log), "Bearer id-B");
    // Add A back: both are usable, and calls take turns between them.
    assert!(tts::import_web_session(&dir.join("eleven_tts.py")).unwrap().added);
    assert_eq!(tts::web_sessions().len(), 2);
    assert_eq!(tts::max_parallel(&cfg), 4);
    let mut used_a = Vec::new();
    for word in ["Năm.", "Sáu.", "Bảy.", "Tám."] {
        tts::synthesize_bytes(&http, &cfg, word, tts::Format::Pcm).await.unwrap();
        used_a.push(used_bearer(&log).starts_with("Bearer id-A"));
    }
    assert!(used_a.contains(&true) && used_a.contains(&false), "{used_a:?}");
    // A runs out in the middle: B says it instead, and A waits.
    for _ in 0..3 {
        tts::synthesize_bytes(&http, &cfg, "A is out", tts::Format::Pcm).await.unwrap();
        assert_eq!(used_bearer(&log), "Bearer id-B");
    }
    assert!(tts::web_sessions().iter().any(|s| s.exhausted_until > 0));

    // The API-key path.
    let mut api = cfg.clone();
    api.auth = "apiKey".into();
    assert!(!tts::ready(&api));
    api.api_key = Some("xi-test".into());
    assert!(tts::ready(&api));
    tts::synthesize_bytes(&http, &api, "Hello.", tts::Format::Pcm).await.unwrap();
    {
        let l = log.lock().unwrap();
        let r = l.iter().rev().find(|r| r.path.starts_with("/v1/text-to-speech/")).unwrap();
        assert_eq!(r.path, format!("/v1/text-to-speech/{}/stream", tts::DEFAULT_VOICE));
        assert_eq!(r.header("xi-api-key"), Some("xi-test"));
        assert_eq!(r.json()["model_id"], tts::DEFAULT_API_MODEL);
        assert_eq!(r.json()["voice_settings"]["similarity_boost"], json!(0.75));
    }

    assert!(tts::web_sign_out());
    assert!(!tts::web_signed_in());
    assert!(!tts::ready(&cfg));

    // An antivirus puts its own certificate in front of every server. The owner
    // was told so only while the ID token of the last hour was still good, not
    // when the sign-in failed, nor with an API key.
    let id = punibot_core::remote::tls::generate_identity(None).unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(punibot_core::remote::tls::build_server_config(&id).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let strange = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let tries = Arc::new(Mutex::new(0usize));
    let count = tries.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            *count.lock().unwrap() += 1;
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let _ = acceptor.accept(tcp).await;
            });
        }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    cfg.extra.insert("tokenUrl".into(), json!(format!("{strange}/token")));
    api.extra.insert("apiBase".into(), json!(strange));
    tts::import_web_session(&dir.join("eleven_tts.py")).unwrap();
    let said = [
        tts::transcribe(&http, &cfg, vec![0u8; 64], "voice.wav", "audio/wav", Some("vi")).await.unwrap_err(),
        tts::usage_all(&http, &cfg).await.remove(0).1.unwrap_err(),
        tts::usage_all(&http, &api).await.remove(0).1.unwrap_err(),
    ];
    assert!(said.iter().all(|s| s.contains("puts its own certificate") && s.contains("Kaspersky")), "{said:?}");
    assert!(!tts::web_sessions()[0].expired, "the sign-in is still good");
    // Nothing was sent yet, so each was tried three times.
    assert_eq!(*tries.lock().unwrap(), 9);
    assert!(tts::web_sign_out());
}

/// A spoken message reaches the model with the voice note; the chat shows only what was said.
#[tokio::test]
async fn spoken_messages_carry_the_voice_note() {
    let _home = scratch_home();
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = fake_server(
        Arc::new(|r: &Req| {
            if r.path.ends_with("/chat/completions") {
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Chào bạn!\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                (200, "text/event-stream", body.as_bytes().to_vec())
            } else {
                (404, "text/plain", Vec::new())
            }
        }),
        log.clone(),
    )
    .await;
    let root = std::env::temp_dir().join(format!("punibot-tts-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert("custom".to_string(), ProviderConfig { api_base: Some(format!("{base}/v1")), api_key: Some("test".to_string()), ..Default::default() });
    cfg.tts.model_id = "eleven_v4".into();
    let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
    let mut rx = state.subscribe();
    commands::submit(&state, UserInput { chat_id: "voice-chat".into(), text: "hôm nay thế nào".into(), attachments: vec![], model_preset: None, voice: true }).await;
    let mut shown = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv()).await.expect("turn timed out").unwrap();
        if ev.chat_id.as_deref() != Some("voice-chat") {
            continue;
        }
        match ev.parsed() {
            AgentEvent::UserMessage { text, .. } => shown = Some(text),
            AgentEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    assert_eq!(shown.as_deref(), Some("hôm nay thế nào"));
    let l = log.lock().unwrap();
    let body = l.iter().find(|r| r.path.ends_with("/chat/completions")).unwrap().json();
    let last_user = body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap().to_string();
    assert!(last_user.contains("hôm nay thế nào") && last_user.contains("[Voice:") && last_user.contains("[laughs]"), "{last_user}");
}

/// Live: `PUNIBOT_TTS_SCRIPT=<path to eleven_tts.py> cargo test -p punibot-core --test tts -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn live_elevenlabs() {
    let Ok(script) = std::env::var("PUNIBOT_TTS_SCRIPT") else {
        println!("skipped: set PUNIBOT_TTS_SCRIPT");
        return;
    };
    let _home = scratch_home();
    let imported = tts::import_web_session(std::path::Path::new(&script)).unwrap();
    println!("imported from {}: voice {}, model {}", imported.source, imported.voice_id, imported.model_id);
    let mut cfg = TtsConfig::default();
    if let Ok(m) = std::env::var("PUNIBOT_TTS_MODEL") {
        cfg.model_id = m;
    }
    let http = reqwest::Client::new();
    let t0 = std::time::Instant::now();
    let mut first: Option<Duration> = None;
    let mut total = 0usize;
    tts::synthesize(&http, &cfg, "Xin chào, mình là PUNI.", tts::Format::Pcm, |b| {
        first.get_or_insert(t0.elapsed());
        total += b.len();
        true
    })
    .await
    .unwrap();
    println!("model {}: {total} bytes ({:.2} s of audio), first bytes after {:?}, all after {:?}", tts::model_id(&cfg), total as f32 / 48_000.0, first.unwrap_or_default(), t0.elapsed());
    assert!(total > 24_000);
    // What was just said, heard back through Scribe (16 kHz WAV, like the microphone's).
    let mut pcm = Vec::new();
    tts::synthesize(&http, &cfg, "Hôm nay trời đẹp quá.", tts::Format::Pcm, |b| {
        pcm.extend_from_slice(b);
        true
    })
    .await
    .unwrap();
    // 24 kHz to 16 kHz: keep two samples of every three.
    let samples: Vec<i16> = pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).enumerate().filter(|(i, _)| i % 3 != 2).map(|(_, s)| s).collect();
    let mut wav = Vec::new();
    let data_len = (samples.len() * 2) as u32;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    for v in [16u32.to_le_bytes().to_vec(), 1u16.to_le_bytes().to_vec(), 1u16.to_le_bytes().to_vec(), 16_000u32.to_le_bytes().to_vec(), 32_000u32.to_le_bytes().to_vec(), 2u16.to_le_bytes().to_vec(), 16u16.to_le_bytes().to_vec()] {
        wav.extend_from_slice(&v);
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    let t1 = std::time::Instant::now();
    let heard = tts::transcribe(&http, &cfg, wav, "voice.wav", "audio/wav", None).await.unwrap();
    println!("scribe heard {heard:?} in {:?}", t1.elapsed());
    assert!(heard.to_lowercase().contains("trời"), "{heard}");
    let voices = tts::list_voices(&http, &cfg).await.unwrap();
    println!("{} voices, e.g. {:?}", voices.len(), voices.iter().take(3).map(|v| &v.name).collect::<Vec<_>>());
    let u = tts::usage(&http, &cfg).await.unwrap();
    println!("usage: {} of {} characters ({})", u.used, u.limit, u.tier);
}

/// The model says what the mascot feels: moods arrive as events in their place,
/// the text that is shown and stored has none, and [wait] keeps the microphone open.
#[tokio::test]
async fn moods_are_events_not_text() {
    let _home = scratch_home();
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = fake_server(
        Arc::new(|r: &Req| {
            if !r.path.ends_with("/chat/completions") {
                return (404, "text/plain", Vec::new());
            }
            let asked = r.json()["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
            let parts: &[&str] = if asked.contains("mình muốn là") { &["[wa", "it]"] } else { &["[mo", "od: happy, wave] Chào", " bạn! [mood: wi", "nk] Xem [1] nhé."] };
            let mut body = String::new();
            for p in parts {
                body.push_str(&format!("data: {}\n\n", json!({ "choices": [{ "delta": { "content": p } }] })));
            }
            body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
            (200, "text/event-stream", body.into_bytes())
        }),
        log.clone(),
    )
    .await;
    let root = std::env::temp_dir().join(format!("punibot-mood-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert("custom".to_string(), ProviderConfig { api_base: Some(format!("{base}/v1")), api_key: Some("test".to_string()), ..Default::default() });
    let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
    punibot_core::mood::set_active(true);
    let mut rx = state.subscribe();
    let mut run = async |text: &str, voice: bool| {
        commands::submit(&state, UserInput { chat_id: "mood-chat".into(), text: text.into(), attachments: vec![], model_preset: None, voice }).await;
        let mut seen: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await.expect("turn timed out").unwrap();
            match ev.parsed() {
                AgentEvent::Delta { text, .. } => seen.push(format!("text:{text}")),
                AgentEvent::Mood { mood, gesture } => seen.push(format!("mood:{mood}/{}", gesture.unwrap_or_default())),
                AgentEvent::VoiceWait => seen.push("wait".into()),
                AgentEvent::StreamEnd { text, .. } => seen.push(format!("end:{text}")),
                AgentEvent::TurnEnd { outcome, .. } => {
                    seen.push(outcome);
                    return seen;
                }
                _ => {}
            }
        }
    };
    let first = run("chào PUNI", false).await;
    assert_eq!(first, ["mood:happy/wave", "text:Chào", "text: bạn! ", "mood:wink/", "text:Xem [1] nhé.", "end:Chào bạn! Xem [1] nhé.", "completed"]);
    let stored = state.db.lock().unwrap().get_messages("websocket:mood-chat").unwrap();
    assert_eq!(stored.last().unwrap().content, "Chào bạn! Xem [1] nhé.");
    let second = run("mình muốn là", true).await;
    assert_eq!(second, ["wait", "completed"]);
    let third = run("đặt lịch họp ngày mai", true).await;
    assert_eq!(third.last().unwrap(), "completed");
    punibot_core::mood::set_active(false);
    run("không có mặt", false).await;
    let l = log.lock().unwrap();
    let calls: Vec<Value> = l.iter().filter(|r| r.path.ends_with("/chat/completions")).map(|r| r.json()).collect();
    let system = |i: usize| calls[i]["messages"][0]["content"].to_string();
    assert!(system(0).contains("# Your face") && !system(3).contains("# Your face"));
    // Every message carries the reminder while she is there (what was sent once
    // is sent again as it was), and none of them is stored with it.
    let reminders = |i: usize| calls[i]["messages"].to_string().matches("[Your face:").count();
    assert_eq!([reminders(0), reminders(1), reminders(3)], [1, 2, 0]);
    assert!(stored.iter().all(|m| !m.content.contains("[Your face:")));
    // The rest of a cut-off message comes after its beginning.
    let all = calls[2]["messages"].to_string();
    assert!(all.find("mình muốn là").unwrap() < all.find("đặt lịch họp ngày mai").unwrap());
}

/// The signs of a spoken conversation do something only in one: the same
/// characters in code stay, and nothing opens the microphone for a typed message.
#[tokio::test]
async fn signs_do_nothing_for_a_typed_message() {
    let _home = scratch_home();
    let hook = "```js\nuseEffect(run, [wait]);\n```";
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = fake_server(
        Arc::new(move |r: &Req| {
            if !r.path.ends_with("/chat/completions") {
                return (404, "text/plain", Vec::new());
            }
            let sent = r.json()["messages"].as_array().unwrap().clone();
            let mut asked = sent.last().unwrap()["content"].to_string();
            // Asked again behind the message: only the third time PUNI says why.
            let again = asked.contains("without a reply");
            if again {
                asked = sent[sent.len() - 2]["content"].to_string();
            }
            let said = [("viết hook", hook), ("tạm biệt", "Hẹn gặp lại nhé! [bye]"), ("hát đi", "[speak] La la la"), ("mình muốn", if again { "Mình nghe đây." } else { "[wait]" }), ("chờ đã", "[wait]")];
            let said = said.iter().find(|(q, _)| asked.contains(q)).map_or("?", |(_, a)| *a);
            let body = format!("data: {}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n", json!({ "choices": [{ "delta": { "content": said } }] }));
            (200, "text/event-stream", body.into_bytes())
        }),
        log.clone(),
    )
    .await;
    let root = std::env::temp_dir().join(format!("punibot-signs-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert("custom".to_string(), ProviderConfig { api_base: Some(format!("{base}/v1")), api_key: Some("test".to_string()), ..Default::default() });
    // No answer is read aloud here, so the model was not asked for `[speak]`.
    cfg.tts.speak_replies = "off".into();
    let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
    let mut rx = state.subscribe();
    for (text, voice, want) in [
        ("viết hook", false, vec![hook, "completed"]),
        ("viết hook", true, vec![hook, "completed"]),
        ("tạm biệt", false, vec!["Hẹn gặp lại nhé!", "completed"]),
        ("tạm biệt", true, vec!["Hẹn gặp lại nhé!", "bye", "completed"]),
        ("hát đi", false, vec!["La la la", "completed"]),
        ("mình muốn", true, vec!["wait", "completed"]),
        // Typed, that is no answer: the model is asked again, and only when that
        // does not help the user is told so.
        ("mình muốn", false, vec!["Mình nghe đây.", "completed"]),
        ("chờ đã", false, vec!["failed"]),
    ] {
        let before = log.lock().unwrap().len();
        commands::submit(&state, UserInput { chat_id: "signs-chat".into(), text: text.into(), attachments: vec![], model_preset: None, voice }).await;
        let (mut words, mut seen) = (String::new(), Vec::new());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await.expect("turn timed out").unwrap();
            match ev.parsed() {
                AgentEvent::Delta { text, .. } => words.push_str(&text),
                AgentEvent::Speak => seen.push("speak".to_string()),
                AgentEvent::VoiceWait => seen.push("wait".to_string()),
                AgentEvent::VoiceBye => seen.push("bye".to_string()),
                AgentEvent::TurnEnd { outcome, .. } => {
                    seen.push(outcome);
                    break;
                }
                _ => {}
            }
        }
        if !words.is_empty() {
            seen.insert(0, words.trim_end().to_string());
        }
        assert_eq!(seen, want, "{text} (spoken: {voice})");
        let requests = log.lock().unwrap()[before..].iter().filter(|r| r.path.ends_with("/chat/completions")).count();
        assert_eq!(requests, if !voice && ["mình muốn", "chờ đã"].contains(&text) { 3 } else { 1 }, "{text} (spoken: {voice})");
    }
    let stored = state.db.lock().unwrap().get_messages("websocket:signs-chat").unwrap();
    assert_eq!(stored[1].content, hook);
}

/// Spoken to, PUNI answers with its voice: the tool that makes audio files is
/// there only when a file is asked for. A typed wish to hear something makes the
/// model begin with [speak], which is an event, not text.
#[tokio::test]
async fn asked_to_tell_something_it_speaks() {
    let _home = scratch_home();
    let log = Arc::new(Mutex::new(Vec::new()));
    let base = fake_server(
        Arc::new(|r: &Req| {
            if !r.path.ends_with("/chat/completions") {
                return (404, "text/plain", Vec::new());
            }
            let messages = r.json()["messages"].as_array().cloned().unwrap_or_default();
            // Asked to sing, the model reaches for a file first.
            if messages.last().is_some_and(|m| m["role"] == "user" && m["content"].to_string().contains("Hát một câu")) {
                let call = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "s1", "function": {"name": "text_to_speech", "arguments": "{\"text\":\"la la la\"}"}}]}}]});
                let body = format!("data: {call}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n");
                return (200, "text/event-stream", body.into_bytes());
            }
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"[speak] Ngày xưa có một con cáo.\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            (200, "text/event-stream", body.as_bytes().to_vec())
        }),
        log.clone(),
    )
    .await;
    let root = std::env::temp_dir().join(format!("punibot-speak-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".to_string();
    cfg.agents.defaults.provider = "custom".to_string();
    cfg.providers.insert("custom".to_string(), ProviderConfig { api_base: Some(format!("{base}/v1")), api_key: Some("test".to_string()), ..Default::default() });
    cfg.tts.auth = "apiKey".into();
    cfg.tts.api_key = Some("k".into());
    let state = AppState::new(cfg, DbStore::open(&root.join("sessions.sqlite3")).unwrap());
    let mut rx = state.subscribe();
    let mut seen = Vec::new();
    for (text, voice) in [("Tôi muốn nghe truyện cười", true), ("Kể chuyện rồi lưu thành file mp3 nhé", true), ("kể chuyện cho mình nghe", false), ("Hát một câu đi", true)] {
        commands::submit(&state, UserInput { chat_id: "speak-chat".into(), text: text.into(), attachments: vec![], model_preset: None, voice }).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv()).await.expect("turn timed out").unwrap();
            match ev.parsed() {
                AgentEvent::Speak => seen.push("speak".to_string()),
                AgentEvent::Delta { text, .. } => seen.push(text),
                AgentEvent::TurnEnd { .. } => break,
                _ => {}
            }
        }
    }
    assert_eq!(seen[..2], ["speak".to_string(), "Ngày xưa có một con cáo.".to_string()]);
    let l = log.lock().unwrap();
    let calls: Vec<Value> = l.iter().filter(|r| r.path.ends_with("/chat/completions")).map(|r| r.json()).collect();
    // The list of tools is the same whether the user talks or types (the
    // provider keeps the chat in its cache); in a spoken turn that asks for no
    // file the tool says that the answer is the voice.
    assert!(calls[0]["tools"].to_string().contains("text_to_speech:"), "behind tool_search");
    // (Not the system prompt: another test turns the mascot on and off.)
    assert!(calls.iter().all(|c| c["tools"] == calls[0]["tools"]));
    let sung = calls.last().unwrap()["messages"].as_array().unwrap().last().unwrap().clone();
    assert!(sung["role"] == "tool" && sung["content"].as_str().unwrap().contains("the words of your answer are the voice"), "{sung}");
    assert!(calls[2]["messages"][0]["content"].to_string().contains("# Your voice"));
    assert!(tts::wants_file("Thu âm câu này giúp mình") && !tts::wants_file("Tôi muốn nghe chị cười"));
}
