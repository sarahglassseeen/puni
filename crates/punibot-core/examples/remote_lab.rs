//! Interactive remote server lab for cross-language Kotlin <-> Rust E2E testing.
//!
//! Starts a real `punibot_core::remote` server using a scratch `PUNIBOT_HOME`,
//! a fake OpenAI SSE backend, prints one JSON ready line on stdout, and accepts
//! JSON commands on stdin:
//!   - `{"cmd":"new_code"}`
//!   - `{"cmd":"status"}`
//!   - `{"cmd":"revoke_all"}`
//!   - `{"cmd":"ask_approval"}`
//!   - `{"cmd":"ask_user"}`
//!   - `{"cmd":"ask_plan"}`
//!   - `{"cmd":"quit"}`

use std::io::{self, BufRead, Write};

use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::local_session_key;
use punibot_core::remote;
use punibot_core::sessions;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

fn emit(v: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

async fn fake_openai() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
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
                let chunks = [
                    json!({"choices":[{"delta":{"reasoning_content":"Checking lab request..."}}]}),
                    json!({"choices":[{"delta":{"content":"Xin chào "}}]}),
                    json!({"choices":[{"delta":{"content":"from PUNI remote_lab!"}}]}),
                    json!({"choices":[],"usage":{"prompt_tokens":14,"completion_tokens":8}}),
                ];
                let mut body = String::new();
                for c in chunks {
                    body.push_str(&format!("data: {c}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

#[tokio::main]
async fn main() {
    let custom_home = std::env::var("PUNIBOT_HOME").ok().filter(|s| !s.trim().is_empty());
    let (root, cleanup) = match custom_home {
        Some(h) => (std::path::PathBuf::from(h), false),
        None => {
            let p = std::env::temp_dir().join(format!("puni-remote-lab-{}", uuid::Uuid::new_v4().simple()));
            std::env::set_var("PUNIBOT_HOME", &p);
            std::env::set_var("DAOZAI_DATA_DIR", p.join("daozai"));
            (p, true)
        }
    };
    let ws = root.join("workspace");
    let _ = std::fs::create_dir_all(ws.join("alpha"));
    let _ = std::fs::create_dir_all(ws.join("beta"));

    let port: u16 = std::env::var("REMOTE_LAB_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    let api_base = fake_openai().await;

    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.provider = "lab_fake".into();
    cfg.agents.defaults.model = "lab-model".into();
    cfg.agents.defaults.model_presets.insert(
        "lab".into(),
        punibot_core::config::ModelPresetConfig {
            model: "lab-model".into(),
            provider: "lab_fake".into(),
            ..Default::default()
        },
    );
    cfg.agents.defaults.model_preset = Some("lab".into());
    cfg.providers.insert(
        "lab_fake".into(),
        ProviderConfig {
            api_key: Some("sk-lab".into()),
            api_base: Some(api_base),
            ..Default::default()
        },
    );
    remote::Settings {
        enabled: true,
        port,
        discoverable: true,
        device_name: "PUNI Remote Lab".into(),
    }
    .write(&mut cfg);

    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg, db);
    let chat_id = sessions::new_chat(&state, None).await;
    let session_key = local_session_key(&chat_id);
    state.db.lock().unwrap().ensure_session(&session_key, None, None).unwrap();

    remote::sync(&state).await;
    let st = remote::status();
    let pc = remote::ensure_pairing_code().expect("pairing code");

    emit(&json!({
        "port": st.port,
        "fp": st.fingerprint,
        "sid": st.server_id,
        "name": st.server_name,
        "code": pc.code,
        "uri": pc.uri,
        "chat_id": chat_id,
        "session_key": session_key,
        "workspace": ws.to_string_lossy(),
    }));

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            if cmd_tx.send(line).is_err() {
                break;
            }
        }
        let _ = cmd_tx.send(r#"{"cmd":"quit"}"#.to_string());
    });

    while let Some(line) = cmd_rx.recv().await {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        match v.get("cmd").and_then(Value::as_str).unwrap_or("") {
            "new_code" => {
                if let Some(code) = remote::regenerate_pairing_code() {
                    emit(&json!({ "event": "code", "code": code.code, "uri": code.uri }));
                }
            }
            "status" => {
                let s = remote::status();
                let devs: Vec<Value> = remote::devices()
                    .into_iter()
                    .map(|d| json!({"id":d.id,"name":d.name,"model":d.model,"online":d.online,"last_ip":d.last_ip}))
                    .collect();
                emit(&json!({"event":"status","running":s.running,"port":s.port,"connected":s.connected_device_ids,"devices":devs}));
            }
            "revoke_all" => {
                let devs = remote::devices();
                let mut count = 0usize;
                for d in devs {
                    if remote::revoke_device(&state, &d.id) == remote::Revocation::Done {
                        count += 1;
                    }
                }
                emit(&json!({ "event": "revoked_all", "count": count }));
            }
            "ask_approval" => {
                let st_c = state.clone();
                let c = chat_id.clone();
                let k = session_key.clone();
                tokio::spawn(async move {
                    let (_tx, cancel) = watch::channel(false);
                    let res = punibot_core::coding::approval::ask(
                        &st_c,
                        &c,
                        &k,
                        "write_file",
                        &json!({"path":"hello.txt","content":"hello from lab\n"}),
                        "lab approval check",
                        &[punibot_core::coding::approval::FILES.to_string()],
                        cancel,
                    )
                    .await;
                    emit(&json!({ "event": "approval_done", "ok": res.is_ok(), "detail": res.err().unwrap_or_default() }));
                });
                emit(&json!({ "event": "asking_approval" }));
            }
            "ask_user" => {
                let st_c = state.clone();
                let c = chat_id.clone();
                tokio::spawn(async move {
                    let (_tx, cancel) = watch::channel(false);
                    let res = punibot_core::ask_user::run(
                        &st_c,
                        &c,
                        &json!({"questions":[{"header":"Theme","question":"Which theme?","options":[{"label":"Light (Recommended)","description":"Warm paper"},{"label":"Dark","description":"Midnight"}]}]}),
                        cancel,
                    )
                    .await;
                    emit(&json!({ "event": "ask_user_done", "result": res.unwrap_or_else(|e| e) }));
                });
                emit(&json!({ "event": "asking_user" }));
            }
            "ask_plan" => {
                let st_c = state.clone();
                let c = chat_id.clone();
                punibot_core::plan_mode::set(&st_c, &session_key, true);
                tokio::spawn(async move {
                    let (_tx, cancel) = watch::channel(false);
                    let res = punibot_core::plan_mode::present(
                        &st_c,
                        &c,
                        &json!({"title":"Lab Plan","plan":"- Step 1: Verify TLS\n- Step 2: Verify WS"}),
                        cancel,
                    )
                    .await;
                    emit(&json!({ "event": "plan_done", "result": res.unwrap_or_else(|e| e) }));
                });
                emit(&json!({ "event": "asking_plan" }));
            }
            "quit" => break,
            _ => {}
        }
    }

    {
        let mut cfg = state.config.write().await;
        remote::Settings { enabled: false, ..Default::default() }.write(&mut cfg);
    }
    remote::sync(&state).await;
    if cleanup {
        let _ = std::fs::remove_dir_all(&root);
    }
}
