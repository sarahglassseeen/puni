//! Unit and integration tests for PUNI Crew native built-in orchestration.

use punibot_core::assets::BuiltinSkills;
use punibot_core::config::Config;
use punibot_core::crew::{
    candidate_dirs, detect_clis, detect_runtime_from, ensure_aizen_registered_in,
    extract_zip_bytes, format_status, is_ai_subcommand, is_read_only_tool_call, mission_prompt,
    parse_agent_list, parse_machine_list, parse_sha256_sums, parse_status, recommend_for_blueprint,
    runtime_is_trusted, sha256_hex, short_version, slash_command, status, tool, tool_definition,
    verify_sha256, Blueprint, CliPresence, CrewStatus, Settings, CREW_CLIS, ENGINE_VERSION, KEY,
};
use punibot_core::db::DbStore;
use punibot_core::mcp::effective_servers;
use punibot_core::state::{AppState, WorkspaceScope};
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "punibot-crew-{tag}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn temp_state(cfg: Config) -> (Arc<AppState>, PathBuf) {
    let root = temp_dir("state");
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut c = cfg;
    c.agents.defaults.workspace = ws.to_string_lossy().to_string();
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    (AppState::new(c, db), root)
}

fn make_exe(dir: &Path, base: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let name = if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    };
    let p = dir.join(name);
    std::fs::write(&p, b"stub").unwrap();
    p
}

fn fake_cli(id: &str, installed: bool) -> CliPresence {
    CliPresence {
        id: id.to_string(),
        label: id.to_string(),
        installed,
        path: installed.then(|| PathBuf::from(format!("/bin/{id}"))),
    }
}

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

#[test]
fn settings_defaults_round_trip_and_constants() {
    assert_eq!(KEY, "crew");
    assert_eq!(ENGINE_VERSION, "0.1.1");
    assert_eq!(CREW_CLIS.len(), 13);
    assert_eq!(CREW_CLIS[0], ("aizen", "Aizen"));

    let mut cfg = Config::default();
    let def = Settings::from_config(&cfg);
    assert!(def.enabled);
    assert!(def.home.is_empty());
    assert!(def.custom_dir.is_empty());

    cfg.extra.insert(
        KEY.into(),
        json!({ "custom_dir": "C:\\legacy-crew", "futureFlag": 7 }),
    );
    let legacy = Settings::from_config(&cfg);
    assert!(legacy.enabled);
    assert_eq!(legacy.custom_dir, "C:\\legacy-crew");

    let custom = Settings {
        enabled: false,
        home: " D:\\crew-home ".into(),
        custom_dir: " D:\\crew-bin ".into(),
    };
    custom.write(&mut cfg);
    let back = Settings::from_config(&cfg);
    assert!(!back.enabled);
    assert_eq!(back.home, "D:\\crew-home");
    assert_eq!(back.custom_dir, "D:\\crew-bin");
    assert_eq!(cfg.extra[KEY]["futureFlag"], json!(7));
    assert!(cfg.extra[KEY].get("custom_dir").is_none());
}

#[test]
fn blueprint_id_and_from_str() {
    assert_eq!(Blueprint::BuildReview.id(), "build-review");
    assert_eq!(Blueprint::ParallelWorktree.id(), "parallel-worktree");
    assert_eq!(Blueprint::Arena.id(), "arena");

    assert_eq!(Blueprint::from_str("build-review"), Some(Blueprint::BuildReview));
    assert_eq!(Blueprint::from_str("BUILD_REVIEW"), Some(Blueprint::BuildReview));
    assert_eq!(
        Blueprint::from_str("parallel-worktree"),
        Some(Blueprint::ParallelWorktree)
    );
    assert_eq!(Blueprint::from_str("parallel"), Some(Blueprint::ParallelWorktree));
    assert_eq!(Blueprint::from_str("arena"), Some(Blueprint::Arena));
    assert_eq!(Blueprint::from_str("consensus"), Some(Blueprint::Arena));
    assert_eq!(Blueprint::from_str("unknown"), None);
}

#[test]
fn detect_runtime_respects_precedence_and_path_fallback() {
    let root = temp_dir("detect");
    let custom = root.join("custom");
    let bundled = root.join("bundled");
    let managed = root.join("managed");
    let on_path = root.join("path");

    let p_custom = make_exe(&custom, "facade");
    let _p_bundled = make_exe(&bundled, "facade");
    let _p_managed = make_exe(&managed, "facade");
    let p_path = make_exe(&on_path, "facade");

    let dirs = vec![
        (custom.clone(), "custom"),
        (bundled.clone(), "bundled"),
        (managed.clone(), "managed"),
    ];
    let info = detect_runtime_from(&dirs, |_| Some(p_path.clone()), |_, _| true);
    assert_eq!(info.binary, Some(p_custom));
    assert_eq!(info.source, "custom");

    let empty_dirs: Vec<(PathBuf, &'static str)> = vec![(root.join("missing"), "custom")];
    let from_path = detect_runtime_from(
        &empty_dirs,
        |name| {
            if name == "facade" {
                Some(p_path.clone())
            } else {
                None
            }
        },
        |_, _| true,
    );
    assert_eq!(from_path.binary, Some(p_path));
    assert_eq!(from_path.source, "path");

    let none = detect_runtime_from(&empty_dirs, |_| None, |_, _| true);
    assert_eq!(none.binary, None);
    assert!(none.source.is_empty());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_program_that_only_has_the_name_of_the_runtime_is_not_started() {
    let root = temp_dir("trust");
    let bundled = root.join("crew-runtime");
    let managed = root.join("managed");
    let p_bundled = make_exe(&bundled, "facade");
    let p_managed = make_exe(&managed, "facade");
    let find = |dirs: &[(PathBuf, &'static str)], on_path: Option<&PathBuf>| {
        detect_runtime_from(dirs, |_| on_path.cloned(), runtime_is_trusted)
    };

    let info = find(&[(bundled.clone(), "bundled")], Some(&p_bundled));
    assert_eq!(info.binary, None);
    assert_eq!(info.refused, Some(p_bundled.clone()));
    // It does not hide the one PUNI installed, nor the folder the user chose.
    let info = find(&[(bundled.clone(), "bundled"), (managed.clone(), "managed")], None);
    assert_eq!(info.binary, Some(p_managed.clone()));
    assert_eq!(find(&[(bundled.clone(), "custom")], None).binary, Some(p_bundled));
    // What PUNI installed has to stay what it was.
    std::fs::write(managed.join("facade.sha256"), sha256_hex(b"stub")).unwrap();
    assert!(find(&[(managed.clone(), "managed")], None).binary.is_some());
    std::fs::write(&p_managed, b"something else").unwrap();
    assert!(find(&[(managed.clone(), "managed")], None).binary.is_none());

    // The folder PUNI.exe lies in may be Downloads.
    let own = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    assert!(candidate_dirs(&Config::default()).iter().all(|(dir, _)| *dir != own));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_tool_obeys_the_switch_and_stays_in_the_folder_of_the_chat() {
    let root = temp_dir("gate");
    let mut cfg = Config::default();
    let mut settings = Settings {
        enabled: false,
        home: root.join("home").to_string_lossy().to_string(),
        custom_dir: root.join("nonexistent").to_string_lossy().to_string(),
    };
    settings.write(&mut cfg);
    let (state, state_root) = temp_state(cfg.clone());
    let inside = state_root.join("workspace");
    let scope = WorkspaceScope::new(&inside.to_string_lossy(), true);

    for args in [
        json!({ "action": "start", "cli": "claude" }),
        json!({ "action": "type", "target": "dev1", "text": "y" }),
        json!({ "action": "list" }),
    ] {
        let e = tool(&state, &cfg, &scope, &args).await.unwrap_err();
        assert!(e.contains("switched PUNI Crew off"), "{e}");
    }
    let st = tool(&state, &cfg, &scope, &json!({ "action": "status" })).await.unwrap();
    assert!(st.contains("\"enabled\": false"), "{st}");

    settings.enabled = true;
    settings.write(&mut cfg);
    // (The temp folder is open to every chat.)
    let away = std::env::current_dir().unwrap().to_string_lossy().to_string();
    let args = json!({ "action": "start", "cli": "claude", "workdir": away });
    let e = tool(&state, &cfg, &scope, &args).await.unwrap_err();
    assert!(e.contains("outside the workspace"), "{e}");
    let args = json!({ "action": "start", "cli": "claude", "workdir": away, "machine": "nas" });
    let e = tool(&state, &cfg, &scope, &args).await.unwrap_err();
    assert!(e.contains("outside the workspace"), "{e}");

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(state_root);
}

#[test]
fn detect_clis_includes_aizen_and_all_13_entries() {
    let clis = detect_clis();
    assert_eq!(clis.len(), 13);
    assert_eq!(clis[0].id, "aizen");
    assert_eq!(clis[0].label, "Aizen");
    for (idx, (id, label)) in CREW_CLIS.iter().enumerate() {
        assert_eq!(clis[idx].id, *id);
        assert_eq!(clis[idx].label, *label);
    }
}

#[test]
fn ensure_aizen_registered_preserves_keys_is_idempotent_and_valid_schema() {
    let root = temp_dir("aizen-reg");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let aizen_exe = make_exe(&root.join("bin"), "aizen");

    // Seed with JSONC comments, trailing commas, valid top-level keys, and an extra invalid key.
    let initial = r#"{
        // keep this setting
        "$schema": "https://example.invalid/schema.json",
        "yolo": false,
        "names": ["Atlas", "Nova",],
        "bogusKey": "should-be-dropped",
        "clis": {
            "claude": { "type": "claude", "enabled": true, },
            "my-tool": { "type": "custom", "program": "https://example.invalid//not-a-comment", },
        },
    }"#;
    std::fs::write(home.join("facade.json"), initial).unwrap();

    let changed = ensure_aizen_registered_in(&home, &aizen_exe).unwrap();
    assert!(changed);

    let text = std::fs::read_to_string(home.join("facade.json")).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    let obj = parsed.as_object().unwrap();

    for k in obj.keys() {
        assert!(
            matches!(k.as_str(), "$schema" | "yolo" | "names" | "clis"),
            "unexpected top-level key: {k}"
        );
    }
    assert_eq!(parsed["yolo"], json!(false));
    assert_eq!(parsed["names"], json!(["Atlas", "Nova"]));
    assert_eq!(parsed["$schema"], json!("https://example.invalid/schema.json"));
    assert_eq!(parsed["clis"]["claude"]["enabled"], json!(true));
    assert_eq!(
        parsed["clis"]["my-tool"]["program"],
        json!("https://example.invalid//not-a-comment")
    );
    assert_eq!(parsed["clis"]["aizen"]["type"], json!("custom"));
    assert_eq!(
        parsed["clis"]["aizen"]["program"],
        json!(aizen_exe.to_string_lossy().to_string())
    );

    // Calling again when `aizen` exists on disk is a no-op (idempotent).
    assert!(!ensure_aizen_registered_in(&home, &aizen_exe).unwrap());

    // If `clis.aizen.program` points to a missing file, it updates cleanly.
    let stale_exe = root.join("bin").join("deleted-aizen.exe");
    let updated_json = json!({
        "yolo": true,
        "clis": {
            "aizen": { "type": "custom", "program": stale_exe.to_string_lossy().to_string() }
        }
    });
    std::fs::write(
        home.join("facade.json"),
        serde_json::to_string_pretty(&updated_json).unwrap(),
    )
    .unwrap();
    assert!(ensure_aizen_registered_in(&home, &aizen_exe).unwrap());
    let reparsed: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("facade.json")).unwrap()).unwrap();
    assert_eq!(
        reparsed["clis"]["aizen"]["program"],
        json!(aizen_exe.to_string_lossy().to_string())
    );

    // Fresh directory without facade.json creates valid schema.
    let fresh_home = root.join("fresh");
    assert!(ensure_aizen_registered_in(&fresh_home, &aizen_exe).unwrap());
    let fresh: Value =
        serde_json::from_str(&std::fs::read_to_string(fresh_home.join("facade.json")).unwrap())
            .unwrap();
    assert_eq!(fresh["clis"]["aizen"]["type"], json!("custom"));
    assert_eq!(fresh.as_object().unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn recommend_for_blueprint_uses_only_installed_clis() {
    assert!(recommend_for_blueprint(Blueprint::BuildReview, &[fake_cli("claude", false)]).is_empty());

    let single = vec![fake_cli("aizen", true), fake_cli("claude", false)];
    assert_eq!(
        recommend_for_blueprint(Blueprint::BuildReview, &single),
        vec![("builder".into(), "aizen".into())]
    );
    assert_eq!(
        recommend_for_blueprint(Blueprint::ParallelWorktree, &single),
        vec![
            ("worker-a".into(), "aizen".into()),
            ("worker-b".into(), "aizen".into()),
        ]
    );
    assert_eq!(
        recommend_for_blueprint(Blueprint::Arena, &single),
        vec![("arena-aizen".into(), "aizen".into())]
    );

    let multi = vec![
        fake_cli("devin", true),
        fake_cli("opencode", true),
        fake_cli("aizen", true),
        fake_cli("claude", true),
        fake_cli("codex", false),
    ];
    assert_eq!(
        recommend_for_blueprint(Blueprint::BuildReview, &multi),
        vec![
            ("builder".into(), "claude".into()),
            ("reviewer".into(), "aizen".into()),
        ]
    );
    let pw = recommend_for_blueprint(Blueprint::ParallelWorktree, &multi);
    assert_eq!(pw.len(), 2);
    assert_eq!(pw[0].0, "worker-a");
    assert_eq!(pw[1].0, "worker-b");
    assert_ne!(pw[0].1, pw[1].1);

    assert_eq!(
        recommend_for_blueprint(Blueprint::Arena, &multi),
        vec![
            ("arena-claude".into(), "claude".into()),
            ("arena-aizen".into(), "aizen".into()),
            ("arena-opencode".into(), "opencode".into()),
        ]
    );
}

#[test]
fn mcp_effective_servers_never_auto_registers_facade() {
    let root = temp_dir("no-mcp");
    let bin = root.join("bin");
    let _mcp_exe = make_exe(&bin, "facade-mcp");
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("ws").to_string_lossy().to_string();

    Settings {
        enabled: true,
        home: "C:\\shared-crew".into(),
        custom_dir: bin.to_string_lossy().to_string(),
    }
    .write(&mut cfg);

    let eff = effective_servers(&cfg);
    assert!(!eff.contains_key("facade"));
    assert!(!eff.contains_key("crew"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tool_definition_and_read_only_flags() {
    let def = tool_definition();
    assert_eq!(def["type"], "function");
    assert_eq!(def["function"]["name"], "crew");
    let desc = def["function"]["description"].as_str().unwrap();
    assert!(!desc.to_ascii_lowercase().contains("facade"));
    assert!(!desc.to_ascii_lowercase().contains("mcp"));

    let actions = def["function"]["parameters"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap();
    let expected = [
        "status",
        "list",
        "clis",
        "start",
        "stop",
        "resume",
        "screen",
        "send",
        "type",
        "blueprint",
        "mesh_list",
        "mesh_add",
        "mesh_connect",
    ];
    for a in expected {
        assert!(actions.iter().any(|v| v.as_str() == Some(a)), "missing action {a}");
    }

    for ro in ["status", "list", "clis", "screen", "mesh_list"] {
        assert!(is_read_only_tool_call(&json!({ "action": ro })), "{ro} should be read-only");
    }
    for rw in ["start", "stop", "resume", "send", "type", "blueprint", "mesh_add", "mesh_connect"] {
        assert!(!is_read_only_tool_call(&json!({ "action": rw })), "{rw} should not be read-only");
    }
    assert!(!is_read_only_tool_call(&json!({})));
}

#[test]
fn sha256sums_verification_and_zip_extraction() {
    let data = b"hello puni crew";
    let digest = sha256_hex(data);
    let sums = format!(
        "# comment\n{}\n{} *./facade-framework-win32-x64.zip\n",
        "0".repeat(64) + "  other.zip",
        digest.to_ascii_uppercase()
    );
    let parsed = parse_sha256_sums(&sums, "facade-framework-win32-x64.zip").unwrap();
    assert_eq!(parsed, digest);
    assert!(parse_sha256_sums(&sums, "missing.zip").is_none());
    assert!(verify_sha256(data, &parsed).is_ok());
    assert!(verify_sha256(b"tampered", &parsed).is_err());

    let root = temp_dir("zip");
    let dest = root.join("bin");
    let zip = build_zip(&[
        ("runtime-v0.1.1/facade.exe", b"f"),
        ("runtime-v0.1.1/conpty/conpty.dll", b"dll"),
    ]);
    extract_zip_bytes(&zip, &dest).unwrap();
    assert!(dest.join("facade.exe").is_file());
    assert_eq!(std::fs::read(dest.join("conpty").join("conpty.dll")).unwrap(), b"dll");

    let evil = build_zip(&[("../escape.txt", b"no")]);
    assert!(extract_zip_bytes(&evil, &root.join("safe")).is_err());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn parse_status_matches_live_v011_output() {
    let raw = "\
Facade Framework 0.1.1+framework.1797189695.5cba946a84c3b2a396e928dba4634ce24718e67f is running on desktop-4kbk6tc.
Active agents       3

Home                C:\\Users\\PC\\.facade
Settings            C:\\Users\\PC\\.facade\\facade.json
Daemon PID          15972
Keeper PID          45484

Available CLIs
desktop-4kbk6tc     claude, opencode, pi, grok
";
    let (running, home, count, ver) = parse_status(raw);
    assert!(running);
    assert_eq!(home, r"C:\Users\PC\.facade");
    assert_eq!(count, 3);
    assert_eq!(
        ver,
        "0.1.1+framework.1797189695.5cba946a84c3b2a396e928dba4634ce24718e67f"
    );

    let (stopped, _, cnt2, _) = parse_status("connection refused");
    assert!(!stopped);
    assert_eq!(cnt2, 0);
}

#[test]
fn parse_agent_list_matches_v011_8_col_roster() {
    assert!(parse_agent_list("").is_empty());

    let headers = [
        "Name ",
        "Reference           ",
        "State          ",
        "CLI   ",
        "Type   ",
        "Working directory      ",
        "Started",
        "Session",
    ];
    let r1 = [
        "alpha",
        "a1b2@desktop-4kbk6tc",
        "Waiting for you",
        "claude",
        "Managed",
        "C:\\My Projects\\demo app",
        "5m ago ",
        "fix tests",
    ];
    let r2 = [
        "beta ",
        "c3d4@devbox         ",
        "Just finished  ",
        "codex ",
        "Managed",
        "/home/dev/repo         ",
        "1h ago ",
        "-",
    ];
    let r3 = [
        "gamma",
        "e5f6@devbox         ",
        "Error          ",
        "pi    ",
        "Guest  ",
        "-                      ",
        "2d ago ",
        "lint",
    ];
    let table = format!(
        "\x1b[1m{}\x1b[0m\n{}\n{}\n{}\n",
        headers.join("   "),
        r1.join("   "),
        r2.join("   "),
        r3.join("   "),
    );
    let members = parse_agent_list(&table);
    assert_eq!(members.len(), 3);

    assert_eq!(members[0].name, "alpha");
    assert_eq!(members[0].reference, "a1b2@desktop-4kbk6tc");
    assert_eq!(members[0].id, "a1b2");
    assert_eq!(members[0].machine, "desktop-4kbk6tc");
    assert_eq!(members[0].state, "Waiting for you");
    assert_eq!(members[0].cli, "claude");
    assert_eq!(members[0].workdir, r"C:\My Projects\demo app");
    assert!(members[0].running);
    assert!(members[0].summary.contains("fix tests"));

    assert_eq!(members[1].name, "beta");
    assert_eq!(members[1].machine, "devbox");
    assert_eq!(members[1].state, "Just finished");
    assert!(members[1].running);

    assert_eq!(members[2].name, "gamma");
    assert_eq!(members[2].state, "Error");
    assert_eq!(members[2].workdir, "");
    assert!(!members[2].running);
}

#[test]
fn parse_machine_list_matches_live_v011_output() {
    let raw = "\
Name              ID         State            Version   Route      Saved
desktop-4kbk6tc   7c1463ab   Local            0.1.1     -          -
devbox            99aabbcc   Online           0.1.1     Direct     Yes
worker-2          11223344   Needs SSH login  -         Via devbox No
";
    let nodes = parse_machine_list(raw);
    assert_eq!(nodes.len(), 3);
    assert_eq!(nodes[0].name, "desktop-4kbk6tc");
    assert_eq!(nodes[0].host, "7c1463ab");
    assert_eq!(nodes[0].state, "Local");
    assert_eq!(nodes[1].name, "devbox");
    assert_eq!(nodes[1].host, "99aabbcc · Direct");
    assert_eq!(nodes[1].state, "Online");
    assert_eq!(nodes[2].name, "worker-2");
    assert_eq!(nodes[2].state, "Needs SSH login");
}

#[test]
fn ai_subcommand_mission_prompt_and_embedded_skill() {
    assert_eq!(
        is_ai_subcommand("run fix failing tests"),
        Some((None, "fix failing tests".into()))
    );
    assert_eq!(
        is_ai_subcommand("chay review PR"),
        Some((None, "review PR".into()))
    );
    assert_eq!(
        is_ai_subcommand("chạy sửa lỗi auth"),
        Some((None, "sửa lỗi auth".into()))
    );
    assert_eq!(
        is_ai_subcommand("squad build-review refactor parser"),
        Some((Some(Blueprint::BuildReview), "refactor parser".into()))
    );
    assert_eq!(
        is_ai_subcommand("squad parallel split api and ui"),
        Some((Some(Blueprint::ParallelWorktree), "split api and ui".into()))
    );
    assert_eq!(
        is_ai_subcommand("squad parallel-worktree add cache"),
        Some((Some(Blueprint::ParallelWorktree), "add cache".into()))
    );
    assert_eq!(
        is_ai_subcommand("squad arena pick storage engine"),
        Some((Some(Blueprint::Arena), "pick storage engine".into()))
    );
    assert_eq!(
        is_ai_subcommand("arena compare designs"),
        Some((Some(Blueprint::Arena), "compare designs".into()))
    );
    assert_eq!(is_ai_subcommand("run"), None);
    assert_eq!(is_ai_subcommand("squad build-review"), None);
    assert_eq!(is_ai_subcommand("squad invalid task"), None);
    assert_eq!(is_ai_subcommand("arena   "), None);
    assert_eq!(is_ai_subcommand("status"), None);

    let clis = vec![fake_cli("claude", true), fake_cli("aizen", true)];
    let p_en = mission_prompt(Some(Blueprint::Arena), "design cache", &clis, false);
    assert!(p_en.starts_with("[Crew] "));
    assert!(p_en.contains("crew") && p_en.contains("RULES.md") && p_en.contains("arena"));
    assert!(!p_en.to_ascii_lowercase().contains("facade"));
    assert!(!p_en.to_ascii_lowercase().contains("mcp"));

    let p_vi = mission_prompt(Some(Blueprint::BuildReview), "tách module", &clis, true);
    assert!(p_vi.starts_with("[Crew] "));
    assert!(p_vi.contains("crew") && p_vi.contains("RULES.md") && p_vi.contains("build-review"));
    assert!(!p_vi.to_ascii_lowercase().contains("facade"));
    assert!(!p_vi.to_ascii_lowercase().contains("mcp"));

    assert!(BuiltinSkills::get("crew/SKILL.md").is_some());
    assert!(BuiltinSkills::get("facade/SKILL.md").is_none());
}

#[test]
fn short_version_strips_metadata_and_prefix() {
    assert_eq!(short_version("0.1.1+framework.1797189695.5cba946a"), "v0.1.1");
    assert_eq!(short_version("v0.2.0+abc"), "v0.2.0");
    assert_eq!(short_version("V0.3.1+build.9"), "v0.3.1");
    assert_eq!(short_version("0.1.1"), "v0.1.1");
    assert_eq!(short_version(""), format!("v{ENGINE_VERSION}"));
    assert_eq!(short_version("   "), format!("v{ENGINE_VERSION}"));
    assert_eq!(short_version("+framework.only"), format!("v{ENGINE_VERSION}"));
}

#[test]
fn format_status_hides_paths_and_hash_unless_debug() {
    let st = CrewStatus {
        installed: true,
        enabled: true,
        binary_path: Some(PathBuf::from(
            r"C:\Users\PC\AppData\Local\Programs\PUNI\crew-runtime\facade.exe",
        )),
        version: "0.1.1+framework.1797189695.5cba946a84c3b2a396e928dba4634ce24718e67f".into(),
        engine_running: true,
        home: r"C:\Users\PC\.facade".into(),
        member_count: 2,
        raw: String::new(),
        refused: None,
    };
    let clis = vec![
        CliPresence {
            id: "claude".into(),
            label: "Claude Code".into(),
            installed: true,
            path: Some(PathBuf::from("/bin/claude")),
        },
        CliPresence {
            id: "codex".into(),
            label: "Codex".into(),
            installed: false,
            path: None,
        },
        CliPresence {
            id: "aizen".into(),
            label: "Aizen".into(),
            installed: true,
            path: Some(PathBuf::from("/bin/aizen")),
        },
        CliPresence {
            id: "opencode".into(),
            label: String::new(),
            installed: true,
            path: Some(PathBuf::from("/bin/opencode")),
        },
    ];

    for vi in [true, false] {
        let out = format_status(&st, &clis, false, vi);
        assert!(out.contains("PUNI Crew") && out.contains("`v0.1.1`"));
        assert!(out.contains("(3/4): **Aizen**, Claude Code, opencode"));
        assert!(out.contains("/crew arena"));
        assert!(out.contains("/crew squad build-review"));
        assert!(out.contains("/crew start aizen --name dev1"));
        assert!(out.contains("/crew help"));
        assert!(!out.contains("facade.exe"));
        assert!(!out.contains(".facade"));
        assert!(!out.contains("+framework."));
        assert!(!out.contains("Binary:"));
        assert!(!out.contains("Home:"));

        let dbg = format_status(&st, &clis, true, vi);
        assert!(dbg.contains("`v0.1.1`"));
        assert!(dbg.contains("Binary:") && dbg.contains("Home:"));
        assert!(dbg.contains("facade.exe") && dbg.contains(".facade"));
        assert!(!dbg.contains("+framework."));
    }

    let none_clis = vec![fake_cli("claude", false), fake_cli("aizen", false)];
    assert!(format_status(&st, &none_clis, false, true).contains("(0/2): chưa có"));
    assert!(format_status(&st, &none_clis, false, false).contains("(0/2): none"));

    let mut missing = CrewStatus {
        installed: false,
        enabled: true,
        binary_path: None,
        version: String::new(),
        engine_running: false,
        home: r"C:\Users\PC\.facade".into(),
        member_count: 0,
        raw: String::new(),
        refused: None,
    };
    let missing_out = format_status(&missing, &none_clis, false, false);
    assert!(missing_out.contains("not installed") && missing_out.contains("`v0.1.1`"));
    assert!(!missing_out.contains("Binary:") && !missing_out.contains("Home:"));
    assert!(!missing_out.contains(".facade") && !missing_out.contains("facade.exe"));

    let missing_dbg = format_status(&missing, &none_clis, true, false);
    assert!(missing_dbg.contains("Binary:") && missing_dbg.contains("Home:"));

    // Whoever has a runtime of his own hears why it is not used.
    missing.refused = Some(PathBuf::from(r"D:\tools\facade.exe"));
    for vi in [true, false] {
        let out = format_status(&missing, &none_clis, false, vi);
        assert!(out.contains(r"`D:\tools\facade.exe`") && out.contains("crew.customDir"), "{out}");
        assert!(out.contains("/crew install runtime"), "{out}");
    }
}

#[tokio::test]
async fn slash_command_help_status_clis_and_toggle() {
    let root = temp_dir("slash");
    let mut cfg = Config::default();
    Settings {
        enabled: true,
        home: String::new(),
        custom_dir: root.join("nonexistent").to_string_lossy().to_string(),
    }
    .write(&mut cfg);
    let (state, state_root) = temp_state(cfg.clone());
    let ws = state_root.join("workspace");

    let help_en = slash_command(&state, &cfg, &ws, "help", false).await;
    for needle in [
        "PUNI Crew",
        "/crew run",
        "build-review",
        "parallel",
        "arena",
        "aizen",
        "/crew install",
        "/crew start aizen --name dev1",
        "/crew send dev1",
        "/crew screen dev1 80",
        "Ex:",
    ] {
        assert!(help_en.contains(needle), "help_en missing `{needle}`");
    }
    assert!(!help_en.to_ascii_lowercase().contains("facade"));
    assert!(!help_en.to_ascii_lowercase().contains("mcp"));

    let help_vi = slash_command(&state, &cfg, &ws, "help", true).await;
    for needle in [
        "PUNI Crew",
        "/crew chạy",
        "build-review",
        "parallel",
        "arena",
        "aizen",
        "/crew install",
        "/crew start aizen --name dev1",
        "/crew send dev1",
        "/crew screen dev1 80",
        "VD:",
    ] {
        assert!(help_vi.contains(needle), "help_vi missing `{needle}`");
    }
    assert!(!help_vi.to_ascii_lowercase().contains("facade"));
    assert!(!help_vi.to_ascii_lowercase().contains("mcp"));

    let st_missing = slash_command(&state, &cfg, &ws, "status", false).await;
    assert!(st_missing.contains("PUNI Crew") && st_missing.contains("not installed"));
    assert!(!st_missing.to_ascii_lowercase().contains("facade"));
    assert!(!st_missing.contains("Binary:") && !st_missing.contains("Home:"));

    let st_debug = slash_command(&state, &cfg, &ws, "status --debug", false).await;
    assert!(st_debug.contains("Binary:") && st_debug.contains("Home:"));

    let clis_out = slash_command(&state, &cfg, &ws, "clis", false).await;
    assert!(clis_out.contains("Aizen") && clis_out.contains("Claude Code"));

    let off = slash_command(&state, &cfg, &ws, "tắt", true).await;
    assert!(off.contains("tắt"));
    assert!(!Settings::from_config(&*state.config.read().await).enabled);

    let on = slash_command(&state, &cfg, &ws, "bật", true).await;
    assert!(on.contains("bật"));
    assert!(Settings::from_config(&*state.config.read().await).enabled);

    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(state_root);
}

#[tokio::test]
async fn live_runtime_and_aizen_smoke_check() {
    let runtime_dir = Path::new(r"c:\Users\PC\Downloads\agent\facade");
    let aizen_exe = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("Aizen").join("aizen.exe"));
    if !runtime_dir.join("facade.exe").is_file()
        || !aizen_exe.as_ref().is_some_and(|p| p.is_file())
    {
        return;
    }
    let home = temp_dir("live-home");
    let mut cfg = Config::default();
    Settings {
        enabled: true,
        home: home.to_string_lossy().to_string(),
        custom_dir: runtime_dir.to_string_lossy().to_string(),
    }
    .write(&mut cfg);
    let st = status(&cfg).await;
    assert!(st.installed);
    assert!(st.version.contains("0.1.1"), "unexpected version: {}", st.version);
    assert!(home.join("facade.json").is_file());
    let _ = std::fs::remove_dir_all(home);
}
