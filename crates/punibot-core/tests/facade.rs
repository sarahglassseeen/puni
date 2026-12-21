//! Unit and integration tests for Facade Code sidecar integration.

use punibot_core::assets::BuiltinSkills;
use punibot_core::config::Config;
use punibot_core::db::DbStore;
use punibot_core::facade::{
    detect_binaries_from, extract_zip_bytes, is_run_subcommand, mcp_server_entry,
    parse_agent_list, parse_machine_list, parse_sha256_sums, parse_status, run_prompt,
    sha256_hex, slash_command, status, verify_sha256, Settings, BUILTIN_CLIS, KEY,
    MCP_SERVER_NAME, RELEASE_VERSION,
};
use punibot_core::mcp::effective_servers;
use punibot_core::state::AppState;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("punibot-facade-{tag}-{}", uuid::Uuid::new_v4().simple()));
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
fn settings_defaults_round_trip_and_unknown_keys() {
    assert_eq!(KEY, "facade");
    assert_eq!(MCP_SERVER_NAME, "facade");
    assert_eq!(RELEASE_VERSION, "0.1.1");
    assert_eq!(BUILTIN_CLIS.len(), 12);

    let mut cfg = Config::default();
    let def = Settings::from_config(&cfg);
    assert!(def.enabled);
    assert!(def.home.is_empty());
    assert!(def.custom_dir.is_empty());

    cfg.extra.insert(
        KEY.into(),
        json!({ "custom_dir": "C:\\legacy", "futureFlag": 42 }),
    );
    let legacy = Settings::from_config(&cfg);
    assert!(legacy.enabled);
    assert_eq!(legacy.custom_dir, "C:\\legacy");

    let custom = Settings {
        enabled: false,
        home: " D:\\facade-home ".into(),
        custom_dir: " D:\\facade-bin ".into(),
    };
    custom.write(&mut cfg);
    let back = Settings::from_config(&cfg);
    assert!(!back.enabled);
    assert_eq!(back.home, "D:\\facade-home");
    assert_eq!(back.custom_dir, "D:\\facade-bin");
    assert_eq!(cfg.extra[KEY]["futureFlag"], json!(42));
}

#[test]
fn detect_binaries_respects_priority_and_split_dirs() {
    let root = temp_dir("detect");
    let custom = root.join("custom");
    let bundled = root.join("bundled");
    let adjacent = root.join("adjacent");
    let managed = root.join("managed");
    let home = root.join("home");
    let local_bin = root.join("local_bin");
    let on_path = root.join("path");

    let p_custom = make_exe(&custom, "facade");
    let p_bundled_mcp = make_exe(&bundled, "facade-mcp");
    let _p_bundled = make_exe(&bundled, "facade");
    let _p_adj = make_exe(&adjacent, "facade");
    let _p_managed = make_exe(&managed, "facade");
    let _p_home = make_exe(&home, "facade");
    let _p_local = make_exe(&local_bin, "facade");
    let p_path_cli = make_exe(&on_path, "facade");

    let dirs = vec![
        (custom.clone(), "custom"),
        (bundled.clone(), "bundled"),
        (adjacent.clone(), "adjacent"),
        (managed.clone(), "managed"),
        (home.clone(), "home"),
        (local_bin.clone(), "local_bin"),
    ];
    let info = detect_binaries_from(&dirs, |_| Some(p_path_cli.clone()));
    assert_eq!(info.facade, Some(p_custom));
    assert_eq!(info.facade_mcp, Some(p_bundled_mcp));
    assert_eq!(info.source, "custom");

    let empty_dirs: Vec<(PathBuf, &'static str)> = vec![(root.join("missing"), "custom")];
    let from_path = detect_binaries_from(&empty_dirs, |name| {
        if name == "facade" {
            Some(p_path_cli.clone())
        } else {
            None
        }
    });
    assert_eq!(from_path.facade, Some(p_path_cli));
    assert_eq!(from_path.facade_mcp, None);
    assert_eq!(from_path.source, "path");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn mcp_server_entry_and_effective_servers_behavior() {
    let root = temp_dir("mcp");
    let bin = root.join("bin");
    let mcp_exe = make_exe(&bin, "facade-mcp");
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("ws").to_string_lossy().to_string();

    Settings {
        enabled: true,
        home: "C:\\shared-facade".into(),
        custom_dir: bin.to_string_lossy().to_string(),
    }
    .write(&mut cfg);

    let entry = mcp_server_entry(&cfg).expect("entry when enabled + binary exists");
    assert_eq!(entry["command"], mcp_exe.to_string_lossy().as_ref());
    assert_eq!(entry["args"], json!([]));
    assert_eq!(entry["env"]["FACADE_HOME"], "C:\\shared-facade");

    let eff = effective_servers(&cfg);
    let (plugin, srv) = eff.get(MCP_SERVER_NAME).expect("auto-registered facade MCP");
    assert_eq!(plugin.as_deref(), Some("facade"));
    assert_eq!(srv["command"], mcp_exe.to_string_lossy().as_ref());

    // Explicit user override wins.
    cfg.tools
        .mcp_servers
        .insert(MCP_SERVER_NAME.into(), json!({ "command": "custom-facade-mcp", "args": ["--x"] }));
    let eff_override = effective_servers(&cfg);
    let (plugin, srv) = eff_override.get(MCP_SERVER_NAME).unwrap();
    assert!(plugin.is_none());
    assert_eq!(srv["command"], "custom-facade-mcp");

    // Explicit user disabled entry blocks auto-registration.
    cfg.tools
        .mcp_servers
        .insert(MCP_SERVER_NAME.into(), json!({ "command": "x", "disabled": true }));
    assert!(!effective_servers(&cfg).contains_key(MCP_SERVER_NAME));

    // Disabling facade.enabled drops auto-registration.
    cfg.tools.mcp_servers.clear();
    Settings {
        enabled: false,
        home: String::new(),
        custom_dir: bin.to_string_lossy().to_string(),
    }
    .write(&mut cfg);
    assert!(mcp_server_entry(&cfg).is_none());
    assert!(!effective_servers(&cfg).contains_key(MCP_SERVER_NAME));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn sha256sums_verification_and_zip_extraction() {
    let data = b"hello facade";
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
        ("facade-v0.1.1/facade.exe", b"f"),
        ("facade-v0.1.1/facade-mcp.exe", b"m"),
        ("facade-v0.1.1/conpty/conpty.dll", b"dll"),
    ]);
    extract_zip_bytes(&zip, &dest).unwrap();
    assert!(dest.join("facade.exe").is_file());
    assert!(dest.join("facade-mcp.exe").is_file());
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

Guest MCP           Add \"C:\\Users\\PC\\.facade\\framework\\bin\\facade-mcp.exe\" as a stdio server.

Available CLIs
desktop-4kbk6tc     claude, opencode, pi, grok
";
    let (running, home, count, ver) = parse_status(raw);
    assert!(running);
    assert_eq!(home, r"C:\Users\PC\.facade");
    assert_eq!(count, 3);
    assert_eq!(ver, "0.1.1+framework.1797189695.5cba946a84c3b2a396e928dba4634ce24718e67f");

    let (stopped, _, cnt2, _) = parse_status("connection refused");
    assert!(!stopped);
    assert_eq!(cnt2, 0);
}

#[test]
fn parse_agent_list_matches_v011_8_col_roster() {
    assert!(parse_agent_list("").is_empty());

    // Render with exact 3-space COLUMN_GAP matching `facade list` v0.1.1 verbatim.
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
    let agents = parse_agent_list(&table);
    assert_eq!(agents.len(), 3);

    assert_eq!(agents[0].name, "alpha");
    assert_eq!(agents[0].reference, "a1b2@desktop-4kbk6tc");
    assert_eq!(agents[0].id, "a1b2");
    assert_eq!(agents[0].machine, "desktop-4kbk6tc");
    assert_eq!(agents[0].state, "Waiting for you");
    assert_eq!(agents[0].cli, "claude");
    assert_eq!(agents[0].workdir, r"C:\My Projects\demo app");
    assert!(agents[0].running);
    assert!(agents[0].summary.contains("fix tests"));

    assert_eq!(agents[1].name, "beta");
    assert_eq!(agents[1].machine, "devbox");
    assert_eq!(agents[1].state, "Just finished");
    assert!(agents[1].running);

    assert_eq!(agents[2].name, "gamma");
    assert_eq!(agents[2].state, "Error");
    assert_eq!(agents[2].workdir, "");
    assert!(!agents[2].running);
}

#[test]
fn parse_machine_list_matches_live_v011_output() {
    let raw = "\
Name              ID         State            Version   Route      Saved
desktop-4kbk6tc   7c1463ab   Local            0.1.1     -          -
devbox            99aabbcc   Online           0.1.1     Direct     Yes
worker-2          11223344   Needs SSH login  -         Via devbox No
";
    let machines = parse_machine_list(raw);
    assert_eq!(machines.len(), 3);
    assert_eq!(machines[0].name, "desktop-4kbk6tc");
    assert_eq!(machines[0].host, "7c1463ab");
    assert_eq!(machines[0].state, "Local");
    assert_eq!(machines[1].name, "devbox");
    assert_eq!(machines[1].host, "99aabbcc · Direct");
    assert_eq!(machines[1].state, "Online");
    assert_eq!(machines[2].name, "worker-2");
    assert_eq!(machines[2].state, "Needs SSH login");
}

#[test]
fn run_subcommand_prompt_and_embedded_skill() {
    assert_eq!(is_run_subcommand("run fix failing tests"), Some("fix failing tests"));
    assert_eq!(is_run_subcommand("chay review PR"), Some("review PR"));
    assert_eq!(is_run_subcommand("chạy sửa lỗi auth"), Some("sửa lỗi auth"));
    assert_eq!(is_run_subcommand("run"), None);
    assert_eq!(is_run_subcommand("run   "), None);
    assert_eq!(is_run_subcommand("status"), None);

    let p_en = run_prompt("refactor parser", false);
    assert!(p_en.contains("mcp_facade_*") && p_en.contains("worktree") && p_en.contains("RULES.md"));
    let p_vi = run_prompt("tách module", true);
    assert!(p_vi.contains("mcp_facade_*") && p_vi.contains("worktree") && p_vi.contains("RULES.md"));

    assert!(BuiltinSkills::get("facade/SKILL.md").is_some());
}

#[tokio::test]
async fn slash_command_help_missing_and_toggle() {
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
    assert!(help_en.contains("/facade") && help_en.contains("/team"));
    let help_vi = slash_command(&state, &cfg, &ws, "help", true).await;
    assert!(help_vi.contains("/facade install"));

    let st_missing = slash_command(&state, &cfg, &ws, "status", false).await;
    assert!(st_missing.contains("not installed") || st_missing.contains("Facade Code"));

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
async fn live_facade_exe_smoke_check() {
    let facade_dir = Path::new(r"c:\Users\PC\Downloads\agent\facade");
    if !facade_dir.join("facade.exe").is_file() {
        return;
    }
    let mut cfg = Config::default();
    Settings {
        enabled: true,
        home: String::new(),
        custom_dir: facade_dir.to_string_lossy().to_string(),
    }
    .write(&mut cfg);
    let st = status(&cfg).await;
    assert!(st.installed);
    assert!(st.version.contains("0.1.1"), "unexpected version: {}", st.version);
    assert!(st.daemon_running, "expected live daemon running; raw={}", st.raw);
}
