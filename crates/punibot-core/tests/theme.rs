//! Integration tests for PUNI's `/theme` backend engine, `ui_theme` tool,
//! `AgentEvent::ThemeChanged`, `slash_reply`, and an end-to-end agent turn.

use punibot_core::agent::{admit, TurnInput, TurnRequest};
use punibot_core::assets::BuiltinSkills;
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::events::{local_session_key, AgentEvent};
use punibot_core::sessions;
use punibot_core::state::{AppState, WorkspaceScope};
use punibot_core::theme;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serializes tests that mutate `<data_dir>/themes/`.
static THEME_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn temp_state(api_base: Option<&str>) -> (Arc<AppState>, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("punibot-theme-test-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    if let Some(base) = api_base {
        cfg.agents.defaults.model = "fake-model".to_string();
        cfg.agents.defaults.provider = "custom".to_string();
        cfg.providers.insert(
            "custom".to_string(),
            ProviderConfig {
                api_base: Some(base.to_string()),
                api_key: Some("test".to_string()),
                ..Default::default()
            },
        );
    }
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    (AppState::new(cfg, db), root)
}

fn clean_themes_dir() {
    let dir = theme::themes_dir();
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn sse(chunks: &[Value]) -> String {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

#[test]
fn all_10_builtin_presets_pass_wcag_aa_contrast() {
    let expected = [
        "default",
        "catppuccin",
        "tokyo-night",
        "dracula",
        "nord",
        "everforest",
        "gruvbox",
        "one-dark",
        "vesper",
        "sakura",
    ];
    let themes = theme::list_themes();
    for id in expected {
        assert!(
            themes.iter().any(|t| t.id == id && t.builtin),
            "missing built-in preset '{id}'"
        );
    }
    assert!(themes.iter().filter(|t| t.builtin).count() >= 10);

    // Check every built-in preset's light & dark palettes via ui_theme get.
    let (state, root) = temp_state(None);
    for id in expected {
        let raw = theme::tool(&state, &json!({ "action": "get", "id": id })).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();
        for polarity in ["light", "dark"] {
            let c = &val["contrast"][polarity];
            let fg_bg = c["fgBg"].as_f64().unwrap();
            let body_card = c["bodyCard"].as_f64().unwrap();
            let warnings = c["warnings"].as_array().unwrap();
            assert!(
                fg_bg >= 4.5,
                "{id} {polarity} fg/bg contrast {fg_bg:.2} < 4.5"
            );
            assert!(
                body_card >= 4.5,
                "{id} {polarity} body/card contrast {body_card:.2} < 4.5"
            );
            assert!(
                warnings.is_empty(),
                "{id} {polarity} unexpectedly had contrast warnings: {warnings:?}"
            );
        }
    }

    // Verify exact default light/dark PUNI brand tokens are preserved.
    let raw_def = theme::tool(&state, &json!({ "action": "get", "id": "default" })).unwrap();
    let def: Value = serde_json::from_str(&raw_def).unwrap();
    assert_eq!(def["light"]["bg"], "#FFFFFF");
    assert_eq!(def["light"]["primary"], "#F2591A");
    assert_eq!(def["light"]["fg"], "#141413");
    assert_eq!(def["dark"]["bg"], "#262624");
    assert_eq!(def["dark"]["primary"], "#F26B3A");
    assert_eq!(def["dark"]["fg"], "#FAF9F5");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn hex_and_jsonc_parsing() {
    assert_eq!(theme::parse_hex("#abc").unwrap(), [0xAA, 0xBB, 0xCC]);
    assert_eq!(theme::parse_hex("#1a2B3c").unwrap(), [0x1A, 0x2B, 0x3C]);
    assert_eq!(theme::parse_hex("#0f172a80").unwrap(), [0x0F, 0x17, 0x2A]);
    assert_eq!(theme::parse_hex_rgba("#0f172a80").unwrap(), [0x0F, 0x17, 0x2A, 0x80]);
    assert!(theme::parse_hex("#12345").is_err());
    assert!(theme::parse_hex("#zzzzzz").is_err());

    let jsonc = r##"{
        // comment at top
        "url": "https://example.com/a//b", // inline comment
        "colors": [
            "#fff",
            "#112233", // trailing comma next
        ],
    }"##;
    let parsed = theme::parse_jsonc(jsonc).unwrap();
    assert_eq!(parsed["url"], "https://example.com/a//b");
    assert_eq!(parsed["colors"][1], "#112233");
}

#[test]
fn derive_palette_from_3_seeds_and_contrast_warnings() {
    let p = theme::derive_palette(
        &json!({
            "background": "#101820",
            "foreground": "#ECF2F8",
            "primary": "#7AA2F7"
        }),
        true,
    )
    .unwrap();
    assert_eq!(p.bg, [0x10, 0x18, 0x20]);
    assert_eq!(p.fg, [0xEC, 0xF2, 0xF8]);
    assert_eq!(p.primary, [0x7A, 0xA2, 0xF7]);
    // Light blue primary should automatically choose dark ink.
    assert!(
        theme::contrast_ratio(p.primary_fg, p.primary) > theme::contrast_ratio([255, 255, 255], p.primary)
    );
    assert!(theme::contrast_ratio(p.fg, p.bg) >= 4.5);
    assert!(theme::contrast_ratio(p.body, p.card) >= 4.5);

    // Intentionally poor contrast must emit warnings for self-correction.
    let bad = theme::derive_palette(
        &json!({
            "background": "#808080",
            "foreground": "#909090",
            "body": "#888888",
            "card": "#828282",
            "primary": "#808080",
            "primaryForeground": "#888888",
            "link": "#858585"
        }),
        false,
    )
    .unwrap();
    let (_, warnings) = theme::contrast_report(&bad, "light");
    assert!(warnings.iter().any(|w| w.contains("fg/bg")), "{warnings:?}");
    assert!(warnings.iter().any(|w| w.contains("body/card")), "{warnings:?}");
    assert!(warnings.iter().any(|w| w.contains("primary_fg/primary")), "{warnings:?}");
    assert!(warnings.iter().any(|w| w.contains("link/bg")), "{warnings:?}");
}

#[test]
fn builtin_theme_skill_is_embedded() {
    let file = BuiltinSkills::get("theme/SKILL.md").expect("theme/SKILL.md should be embedded");
    let text = String::from_utf8(file.data.into_owned()).unwrap();
    assert!(text.contains("name: theme"));
    assert!(text.contains("ui_theme"));
    assert!(text.contains("WCAG AA"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn save_apply_delete_reset_lifecycle_emits_theme_changed() {
    let _guard = THEME_LOCK.lock().await;
    clean_themes_dir();
    let (state, root) = temp_state(None);
    let mut bus = state.subscribe();

    // Reject reserved built-in overwrite and delete.
    assert!(theme::tool(
        &state,
        &json!({ "action": "save", "id": "tokyo-night", "seeds": { "background": "#101010", "foreground": "#ffffff", "primary": "#00ffcc" } })
    )
    .is_err());
    assert!(theme::delete_theme(Some(&state), "tokyo-night").is_err());

    // Save with custom wallpaper inside themes dir + clamped opacity + corner radius + font scale.
    let dir = theme::themes_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("bg.png"), b"fake-png").unwrap();
    // Relative traversal outside themes dir must fail.
    assert!(theme::tool(
        &state,
        &json!({
            "action": "save",
            "id": "bad-wp",
            "seeds": { "background": "#111111", "foreground": "#ffffff", "primary": "#2dd4bf" },
            "wallpaper_path": "../escape.png"
        })
    )
    .is_err());

    let saved_raw = theme::tool(
        &state,
        &json!({
            "action": "save",
            "id": "ocean-teal",
            "label": "Ocean Teal",
            "description": "Calm dark teal workspace.",
            "mode": "dark",
            "corner_radius": 99,
            "font_scale": 2.5,
            "wallpaper_path": "bg.png",
            "wallpaper_opacity": 0.95,
            "seeds": {
                "background": "#0F172A",
                "foreground": "#E2E8F0",
                "primary": "#2DD4BF"
            },
            "apply": true
        }),
    )
    .unwrap();
    let saved: Value = serde_json::from_str(&saved_raw).unwrap();
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["applied"], true);
    assert_eq!(saved["contrast"]["warnings"], json!([]));

    let ev = tokio::time::timeout(Duration::from_secs(2), bus.recv()).await.unwrap().unwrap();
    assert!(matches!(ev.parsed(), AgentEvent::ThemeChanged));

    let active = theme::resolved_active();
    assert_eq!(active.id, "ocean-teal");
    assert!(!active.is_default);
    assert_eq!(active.mode.as_deref(), Some("dark"));
    assert_eq!(active.corner_radius, 20); // clamped from 99
    assert_eq!(active.font_scale, Some(1.40)); // clamped from 2.5
    let (wp_path, wp_op) = active.wallpaper.unwrap().unwrap();
    assert!(wp_path.ends_with("bg.png"));
    assert!((wp_op - 0.60).abs() < 1e-5); // clamped from 0.95

    // Apply preset via apply_theme.
    let s = theme::apply_theme(Some(&state), "nord", Some("light")).unwrap();
    assert_eq!(s.id, "nord");
    assert!(matches!(bus.recv().await.unwrap().parsed(), AgentEvent::ThemeChanged));
    assert_eq!(theme::resolved_active().id, "nord");
    assert_eq!(theme::resolved_active().mode.as_deref(), Some("light"));

    // Deleting active custom theme reverts to default and emits ThemeChanged.
    theme::apply_theme(Some(&state), "ocean-teal", None).unwrap();
    let _ = bus.recv().await.unwrap();
    theme::delete_theme(Some(&state), "ocean-teal").unwrap();
    assert!(matches!(bus.recv().await.unwrap().parsed(), AgentEvent::ThemeChanged));
    assert!(theme::resolved_active().is_default);
    assert!(!theme::has_theme("ocean-teal"));

    // Reset restores defaults.
    theme::apply_theme(Some(&state), "gruvbox", None).unwrap();
    let _ = bus.recv().await.unwrap();
    theme::reset(Some(&state)).unwrap();
    assert!(matches!(bus.recv().await.unwrap().parsed(), AgentEvent::ThemeChanged));
    let r = theme::resolved_active();
    assert!(r.is_default);
    assert_eq!(r.mode.as_deref(), Some("system"));
    assert_eq!(r.corner_radius, 12);
    assert_eq!(r.font_scale, None);
    assert_eq!(r.wallpaper, Some(None));

    clean_themes_dir();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_reply_handles_instant_and_freeform_cases() {
    let _guard = THEME_LOCK.lock().await;
    clean_themes_dir();
    let (state, root) = temp_state(None);

    // Empty and free-form return None so commands.rs routes them to agent_prompt.
    assert!(theme::slash_reply(&state, "").is_none());
    assert!(theme::slash_reply(&state, "   ").is_none());
    assert!(theme::slash_reply(&state, "làm giao diện tối màu xanh ngọc").is_none());

    // List (EN & VI).
    let list_en = theme::slash_reply(&state, "list").unwrap();
    assert!(list_en.contains("tokyo-night") && list_en.contains("catppuccin"));
    assert!(theme::slash_reply(&state, "danh sách").unwrap().contains("sakura"));

    // Direct preset switch.
    assert!(theme::slash_reply(&state, "tokyo-night").unwrap().contains("Tokyo Night"));
    assert_eq!(theme::resolved_active().id, "tokyo-night");

    // Mode toggles (EN & VI).
    assert!(theme::slash_reply(&state, "sáng").is_some());
    assert_eq!(theme::resolved_active().mode.as_deref(), Some("light"));
    assert!(theme::slash_reply(&state, "tối").is_some());
    assert_eq!(theme::resolved_active().mode.as_deref(), Some("dark"));
    assert!(theme::slash_reply(&state, "hệ thống").is_some());
    assert_eq!(theme::resolved_active().mode.as_deref(), Some("system"));

    // Explicit `use` / `dùng` and `reset` / `mặc định`.
    assert!(theme::slash_reply(&state, "dùng dracula").unwrap().contains("Dracula"));
    assert_eq!(theme::resolved_active().id, "dracula");
    assert!(theme::slash_reply(&state, "mặc định").is_some());
    assert!(theme::resolved_active().is_default);

    clean_themes_dir();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_turn_gets_ui_theme_in_turn_1_saves_and_emits_theme_changed() {
    let _guard = THEME_LOCK.lock().await;
    clean_themes_dir();

    let calls = Arc::new(AtomicUsize::new(0));
    let seen_tools: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls_srv = calls.clone();
    let seen_srv = seen_tools.clone();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let calls = calls_srv.clone();
            let seen = seen_srv.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let body_start = loop {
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
                        break pos + 4;
                    }
                };
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let req_json: Value = serde_json::from_slice(&buf[body_start..]).unwrap();
                    let names: Vec<String> = req_json["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str).map(str::to_string))
                        .collect();
                    *seen.lock().unwrap() = names;
                }
                let body = if n == 0 {
                    let args = json!({
                        "action": "save",
                        "id": "jade-night",
                        "label": "Jade Night",
                        "description": "Giao diện tối màu xanh ngọc.",
                        "mode": "dark",
                        "seeds": {
                            "background": "#0B191B",
                            "foreground": "#E6F4F1",
                            "primary": "#2DD4BF"
                        },
                        "apply": true
                    })
                    .to_string();
                    sse(&[json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_theme_1",
                                    "function": { "name": "ui_theme", "arguments": args }
                                }]
                            }
                        }]
                    })])
                } else {
                    sse(&[
                        json!({"choices": [{"delta": {"content": "Đã áp dụng jade-night!"}}]}),
                        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 6}}),
                    ])
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let base = format!("http://{addr}/v1");
    let (state, root) = temp_state(Some(&base));
    let mut bus = state.subscribe();
    let chat_id = sessions::new_chat(&state, None).await;
    let session_key = local_session_key(&chat_id);
    let scope = WorkspaceScope::from_default(&state.config.read().await.clone());

    let prompt = theme::agent_prompt("làm giao diện tối màu xanh ngọc");
    assert!(prompt.starts_with("[Theme] "));
    let mut input = TurnInput::user("/theme làm giao diện tối màu xanh ngọc".into(), vec![], vec![]);
    input.model_text = Some(prompt);

    let req = TurnRequest::local(&chat_id, &session_key, input, scope, false);
    let _ = admit(&state, req).await;

    let mut theme_changed = false;
    let mut ui_theme_done = false;
    let mut outcome = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while outcome.is_none() {
        let ev = tokio::time::timeout_at(deadline, bus.recv()).await.expect("turn timed out").unwrap();
        match ev.parsed() {
            AgentEvent::ThemeChanged => theme_changed = true,
            AgentEvent::Message { tool_events, .. } => {
                if tool_events.iter().any(|t| t.name == "ui_theme" && t.status == "done") {
                    ui_theme_done = true;
                }
            }
            AgentEvent::TurnEnd { outcome: o, .. } if ev.chat_id.as_deref() == Some(chat_id.as_str()) => {
                outcome = Some(o);
            }
            _ => {}
        }
    }

    assert_eq!(outcome.as_deref(), Some("completed"));
    assert!(seen_tools.lock().unwrap().iter().any(|n| n == "ui_theme"), "ui_theme must be offered directly in turn 1");
    assert!(ui_theme_done, "ui_theme should have completed");
    assert!(theme_changed, "AgentEvent::ThemeChanged should have been emitted");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let active = theme::resolved_active();
    assert_eq!(active.id, "jade-night");
    assert_eq!(active.mode.as_deref(), Some("dark"));
    assert_eq!(active.dark.bg, [0x0B, 0x19, 0x1B]);
    assert_eq!(active.dark.primary, [0x2D, 0xD4, 0xBF]);

    clean_themes_dir();
    let _ = std::fs::remove_dir_all(root);
}
