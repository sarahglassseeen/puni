use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::oneshot;

use crate::coding::cli_agents;
use crate::config::data_dir;
use crate::state::WorkspaceScope;
use crate::workspaces::{clean_win_path, resolve_command_folder};

const REGISTRY_URLS: [(&str, &str); 3] = [
    ("harness", "https://hkuds.github.io/CLI-Anything/registry.json"),
    ("public", "https://hkuds.github.io/CLI-Anything/public_registry.json"),
    ("extensions", "https://raw.githubusercontent.com/Re-bin/nanobot-extension/main/registry.json"),
];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CatalogCache {
    pub updated_at: i64,
    pub apps: Vec<Value>,
}

fn catalog_cache_path() -> PathBuf {
    data_dir().join("cli_apps_catalog.json")
}

fn installed_path() -> PathBuf {
    data_dir().join("cli_apps_installed.json")
}

fn read_installed_map() -> HashMap<String, Value> {
    let Ok(raw) = fs::read_to_string(installed_path()) else {
        return HashMap::new();
    };
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default()
}

fn write_installed_map(map: &HashMap<String, Value>) {
    if let Some(p) = installed_path().parent() {
        let _ = fs::create_dir_all(p);
    }
    if let Ok(raw) = serde_json::to_string_pretty(map) {
        let _ = fs::write(installed_path(), raw);
    }
}

pub fn installed_cli_app_names() -> Vec<String> {
    read_installed_map().into_keys().collect()
}

fn read_cached_catalog() -> CatalogCache {
    let Ok(raw) = fs::read_to_string(catalog_cache_path()) else {
        return CatalogCache::default();
    };
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).unwrap_or_default()
}

fn write_cached_catalog(cache: &CatalogCache) {
    if let Some(p) = catalog_cache_path().parent() {
        let _ = fs::create_dir_all(p);
    }
    if let Ok(raw) = serde_json::to_string_pretty(cache) {
        let _ = fs::write(catalog_cache_path(), raw);
    }
}

/// The program Windows starts for a name. `where` also lists what it cannot
/// start, and first of all: npm lays a script for Unix shells beside its `.cmd`.
fn command_on_path(cmd: &str) -> Option<String> {
    let clean = cmd.trim();
    if clean.is_empty() {
        return None;
    }
    if let Some(p) = cli_agents::which(clean) {
        return Some(p.to_string_lossy().to_string());
    }
    // One with its extension, or that was installed a moment ago.
    let out = crate::proc::hide_std(std::process::Command::new("where").arg(clean)).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let starts = |p: &str| [".exe", ".cmd", ".bat", ".com"].iter().any(|e| p.to_ascii_lowercase().ends_with(e));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|p| starts(p))
        .map(str::to_string)
}

pub async fn refresh_catalog_if_needed(http: &reqwest::Client, ttl_seconds: u32, force: bool) -> Vec<Value> {
    let cached = read_cached_catalog();
    let now = Utc::now().timestamp();
    if !force && !cached.apps.is_empty() && (now - cached.updated_at) < ttl_seconds as i64 {
        return cached.apps;
    }

    let mut collected = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for (source, url) in REGISTRY_URLS {
        let Ok(resp) = http.get(url).timeout(std::time::Duration::from_secs(12)).send().await else {
            continue;
        };
        let Ok(json_val) = resp.json::<Value>().await else {
            continue;
        };
        let items = json_val
            .get("apps")
            .or_else(|| json_val.get("clis"))
            .or_else(|| json_val.get("plugins"))
            .and_then(|v| v.as_array())
            .or_else(|| json_val.as_array());
        let Some(arr) = items else { continue };
        for row in arr {
            let Some(name) = row.get("name").and_then(|v| v.as_str()).map(|s| s.trim().to_lowercase()) else {
                continue;
            };
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let mut item = row.clone();
            if let Some(obj) = item.as_object_mut() {
                obj.insert("_source".to_string(), json!(source));
            }
            collected.push(item);
        }
    }

    if collected.is_empty() {
        return cached.apps;
    }
    let next = CatalogCache {
        updated_at: now,
        apps: collected.clone(),
    };
    write_cached_catalog(&next);
    collected
}

fn brand_favicon(name: &str) -> String {
    format!("https://cdn.simpleicons.org/{}", urlencoding::encode(name))
}

/// The registry URL a catalog `_source` came from.
pub fn registry_url(source: &str) -> Option<&'static str> {
    REGISTRY_URLS.iter().find(|(s, _)| *s == source).map(|(_, u)| *u)
}

fn str_field<'a>(app: &'a Value, key: &str) -> Option<&'a str> {
    app.get(key).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

/// The shell command `mutate_cli_app` runs for `action` on a catalog row
/// (`install`, `update`) or an installed record (`uninstall`); `None` when
/// it runs none.
pub fn action_command(app: &Value, action: &str) -> Option<String> {
    match action {
        "install" => str_field(app, "install_cmd").map(str::to_string),
        "update" => str_field(app, "update_cmd").or_else(|| str_field(app, "install_cmd")).map(str::to_string),
        "uninstall" => str_field(app, "uninstall_cmd").map(str::to_string).or_else(|| {
            let (own, _) = npm_packages(app);
            (!own.is_empty()).then(|| format!("npm uninstall -g {}", own.join(" ")))
        }),
        _ => None,
    }
}

/// What `npm install -g …` of an app put on this PC: the app itself, and what
/// came beside it. The registry says which package the app is; where it does
/// not, all of them are the app.
fn npm_packages(app: &Value) -> (Vec<&str>, Vec<&str>) {
    let Some((_, words)) = str_field(app, "install_cmd").and_then(|cmd| cmd.split_once("npm install -g ")) else {
        return (Vec::new(), Vec::new());
    };
    let mut all: Vec<&str> = Vec::new();
    // (Up to the next command of the line.)
    let mut words = words.split(['&', '|', ';']).next().unwrap_or("").split_whitespace();
    while let Some(word) = words.next() {
        if matches!(word, "--tag" | "--omit" | "--include" | "--loglevel" | "--registry" | "--prefix") {
            // What follows belongs to it.
            words.next();
        } else if let Some(name) = npm_name(word).filter(|n| !all.contains(n)) {
            all.push(name);
        }
    }
    match str_field(app, "npm_package").and_then(npm_name) {
        Some(own) => (vec![own], all.into_iter().filter(|n| *n != own).collect()),
        None => (all, Vec::new()),
    }
}

/// The name `npm uninstall` knows a package by: without the version. `None` for
/// an option, an address or a repository.
fn npm_name(word: &str) -> Option<&str> {
    let word = word.trim_matches(['"', '\'']);
    let name = word.char_indices().skip(1).find(|(_, c)| *c == '@').map_or(word, |(at, _)| &word[..at]);
    let plain = |s: &str| !s.is_empty() && !s.starts_with(['-', '.', '_']) && s.chars().all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c));
    let good = match name.strip_prefix('@') {
        Some(scoped) => scoped.split_once('/').is_some_and(|(scope, rest)| plain(scope) && plain(rest)),
        None => plain(name),
    };
    good.then_some(name)
}

/// Tells which packages came with an app and stay when it goes: other programs
/// may use them. (An uninstall command of the registry's own knows them itself.)
fn stays_behind(rec: &Value) -> String {
    let (_, beside) = npm_packages(rec);
    if beside.is_empty() || str_field(rec, "uninstall_cmd").is_some() {
        return String::new();
    }
    let (names, words) = (beside.join(", "), beside.join(" "));
    say!(
        " Installed with it and still on this PC, since other programs may use them: {names}. To remove them as well: npm uninstall -g {words}",
        " Được cài kèm và vẫn còn trên máy, vì chương trình khác có thể đang dùng: {names}. Muốn gỡ luôn thì chạy: npm uninstall -g {words}"
    )
}

/// Whether the program of an installed app can still be found.
fn still_there(rec: &Value, name: &str) -> bool {
    let entry = str_field(rec, "entry_point").map_or_else(|| format!("cli-anything-{name}"), str::to_string);
    str_field(rec, "entry_point_path").is_some_and(|p| Path::new(p).is_file()) || command_on_path(&entry).is_some()
}

/// What an install/update/uninstall of a CLI app would do, for the GUI to
/// show before the user confirms.
#[derive(Debug, Clone, Default)]
pub struct CliAppPlan {
    pub name: String,
    pub display_name: String,
    /// The exact command line passed to `cmd /C`, if any.
    pub command: Option<String>,
    /// Catalog source key (`harness`, `public`, `extensions`).
    pub source: String,
    /// Registry the command was read from.
    pub registry_url: String,
    pub homepage: String,
    pub requires: String,
}

/// Look up the command `mutate_cli_app` would run for `action`. Pass the
/// returned command back as `params.confirmed_cmd` so the action refuses to
/// run if the registry changed in between.
pub async fn plan_cli_app_action(
    http: &reqwest::Client,
    ttl_seconds: u32,
    name: &str,
    action: &str,
) -> Result<CliAppPlan, (u16, String)> {
    let name = name.trim().to_lowercase();
    let app = if action == "uninstall" {
        read_installed_map().get(&name).cloned().ok_or_else(|| (404, format!("CLI app '{name}' is not installed")))?
    } else {
        refresh_catalog_if_needed(http, ttl_seconds, false)
            .await
            .into_iter()
            .find(|a| a.get("name").and_then(|v| v.as_str()).map(|s| s.to_lowercase()).as_deref() == Some(name.as_str()))
            .ok_or_else(|| (404, format!("Unknown CLI app '{name}'")))?
    };
    let source = str_field(&app, "_source").or_else(|| str_field(&app, "source")).unwrap_or("harness").to_string();
    Ok(CliAppPlan {
        display_name: str_field(&app, "display_name").unwrap_or(&name).to_string(),
        command: action_command(&app, action),
        registry_url: registry_url(&source).unwrap_or_default().to_string(),
        source,
        homepage: str_field(&app, "homepage").or_else(|| str_field(&app, "source_url")).unwrap_or_default().to_string(),
        requires: str_field(&app, "requires").unwrap_or_default().to_string(),
        name,
    })
}

/// Refuse when the caller confirmed a different command than the one about
/// to run (`params.confirmed_cmd`, `""` for none). No check when absent.
fn check_confirmed(params: &Value, cmd: Option<&str>) -> Result<(), (u16, String)> {
    match params.get("confirmed_cmd").and_then(|v| v.as_str()) {
        Some(confirmed) if confirmed.trim() != cmd.unwrap_or("").trim() => {
            Err((409, "The command from the registry changed since you confirmed it. Review it again.".to_string()))
        }
        _ => Ok(()),
    }
}

/// The last `max` characters of a command's stdout and stderr.
fn output_tail(out: &std::process::Output, max: usize) -> String {
    let mut text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.trim().is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(err.trim());
    }
    let n = text.chars().count();
    if n > max {
        text = format!("…{}", text.chars().skip(n - max).collect::<String>());
    }
    text
}

fn decorate_app(raw: &Value, installed_map: &HashMap<String, Value>) -> Value {
    let name = raw.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
    let display_name = raw
        .get("display_name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&name)
        .to_string();
    let entry_point = raw
        .get("entry_point")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("cli-anything-{name}"));
    let inst_rec = installed_map.get(&name);
    let installed = inst_rec.is_some();
    // Only installed apps need the path; `where` for every catalog row took
    // 10-20 s on a ~100-app catalog.
    let entry_path = inst_rec.and_then(|r| {
        r.get("entry_point_path")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .or_else(|| command_on_path(&entry_point))
    });

    let logo_url = raw
        .get("logo_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| brand_favicon(&name));

    json!({
        "name": name,
        "display_name": display_name,
        "category": raw.get("category").and_then(|v| v.as_str()).unwrap_or("cli"),
        "description": raw.get("description").and_then(|v| v.as_str()).unwrap_or(""),
        "entry_point": entry_point,
        "entry_point_path": entry_path,
        "version": raw.get("version").and_then(|v| v.as_str()).unwrap_or("latest"),
        "source": raw.get("_source").or_else(|| raw.get("source")).and_then(|v| v.as_str()).unwrap_or("harness"),
        "install_cmd": raw.get("install_cmd").and_then(|v| v.as_str()).unwrap_or(""),
        "requires": raw.get("requires").and_then(|v| v.as_str()).unwrap_or(""),
        "logo_url": logo_url,
        "brand_color": raw.get("brand_color").and_then(|v| v.as_str()).unwrap_or("#4F46E5"),
        "installed": installed,
        "install_supported": raw.get("install_cmd").and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty()),
        "status": if installed { "installed" } else { "available" },
    })
}

pub async fn build_cli_apps_payload(
    http: &reqwest::Client,
    ttl_seconds: u32,
    installed_only: bool,
) -> Value {
    let installed_map = read_installed_map();
    if installed_only {
        let apps: Vec<Value> = installed_map
            .values()
            .map(|v| decorate_app(v, &installed_map))
            .collect();
        return json!({
            "apps": apps,
            "installed_count": apps.len(),
        });
    }

    let catalog = refresh_catalog_if_needed(http, ttl_seconds, false).await;
    let mut apps: Vec<Value> = catalog
        .iter()
        .map(|row| decorate_app(row, &installed_map))
        .collect();

    // Ensure manually installed apps appear even if absent from catalog
    for (name, rec) in &installed_map {
        if !apps.iter().any(|a| a.get("name").and_then(|v| v.as_str()) == Some(name.as_str())) {
            apps.push(decorate_app(rec, &installed_map));
        }
    }

    let installed_count = installed_map.len();
    json!({
        "apps": apps,
        "installed_count": installed_count,
    })
}

pub async fn mutate_cli_app(
    http: &reqwest::Client,
    ttl_seconds: u32,
    workspace: &Path,
    action: &str,
    params: &Value,
) -> Result<Value, (u16, String)> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if name.is_empty() {
        return Err((400, "Missing CLI app name".to_string()));
    }

    let catalog = refresh_catalog_if_needed(http, ttl_seconds, false).await;
    let mut installed_map = read_installed_map();

    match action {
        "install" | "update" => {
            let app = catalog
                .iter()
                .find(|a| a.get("name").and_then(|v| v.as_str()).map(|s| s.to_lowercase()) == Some(name.clone()))
                .cloned()
                .ok_or_else(|| (404, format!("Unknown CLI app '{name}'")))?;
            let install_cmd = action_command(&app, action);
            check_confirmed(params, install_cmd.as_deref())?;
            let mut output = String::new();
            if let Some(install_cmd) = install_cmd.as_deref() {
                let out = crate::proc::hide(&mut Command::new("cmd"))
                    .args(["/C", install_cmd])
                    .output()
                    .await
                    .map_err(|e| (500, format!("Install error: {e}")))?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let msg = if stderr.trim().is_empty() { output_tail(&out, 4000) } else { stderr.to_string() };
                    return Err((502, format!("Failed installing '{name}': {msg}")));
                }
                output = output_tail(&out, 4000);
            }
            let entry_point = app
                .get("entry_point")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("cli-anything-{name}"));
            let mut rec = app.clone();
            if let Some(obj) = rec.as_object_mut() {
                obj.insert("installed_at".to_string(), json!(Utc::now().timestamp()));
                if let Some(p) = command_on_path(&entry_point) {
                    obj.insert("entry_point_path".to_string(), json!(p));
                }
            }
            installed_map.insert(name.clone(), rec);
            write_installed_map(&installed_map);

            // Create convenience skill doc if requested
            let skill_dir = workspace.join("skills").join(format!("cli-{name}"));
            let _ = fs::create_dir_all(&skill_dir);
            let skill_md = format!(
                "---\nname: cli-{name}\ndescription: Use installed CLI app '{name}' via run_cli_app\n---\n\n# {name}\n\nUse `run_cli_app` with `name=\"{name}\"` to invoke `{entry_point}`.\n"
            );
            let _ = fs::write(skill_dir.join("SKILL.md"), skill_md);

            let mut payload = build_cli_apps_payload(http, ttl_seconds, false).await;
            payload["last_action"] = json!({ "ok": true, "message": format!("Installed '{name}'"), "output": output });
            Ok(payload)
        }
        "uninstall" => {
            let mut output = String::new();
            // What the owner should know beside "uninstalled".
            let mut note = String::new();
            if let Some(rec) = installed_map.get(&name) {
                let cmd = action_command(rec, "uninstall");
                check_confirmed(params, cmd.as_deref())?;
                if let Some(cmd) = cmd {
                    let ran = crate::proc::hide(&mut Command::new("cmd")).args(["/C", &cmd]).output().await;
                    let done = ran.as_ref().is_ok_and(|out| out.status.success());
                    output = ran.map_or_else(|e| e.to_string(), |out| output_tail(&out, if done { 4000 } else { 1500 }));
                    // Forgotten here, it would be on the PC with no way left to
                    // take it off. One that is gone anyway need not stay listed.
                    if !done && still_there(rec, &name) {
                        return Err((502, say!(
                            "{name} was not uninstalled: the command ended with an error. The app stays in the list, so you can try again; if it is running, close it first.\n{output}",
                            "Chưa gỡ được {name}: lệnh gỡ báo lỗi. Ứng dụng vẫn ở trong danh sách để bạn gỡ lại; nếu nó đang chạy thì hãy đóng nó trước.\n{output}"
                        )));
                    }
                    note = if done {
                        stays_behind(rec)
                    } else {
                        say!(" (The command ended with an error, but the program is not to be found on the PATH.)", " (Lệnh gỡ báo lỗi, nhưng PUNI không thấy chương trình trong PATH nữa.)")
                    };
                }
            }
            installed_map.remove(&name);
            write_installed_map(&installed_map);
            let _ = fs::remove_dir_all(workspace.join("skills").join(format!("cli-{name}")));
            let mut payload = build_cli_apps_payload(http, ttl_seconds, false).await;
            payload["last_action"] = json!({ "ok": true, "message": format!("Uninstalled '{name}'.{note}"), "note": note, "output": output });
            Ok(payload)
        }
        "test" => {
            let rec = installed_map
                .get(&name)
                .ok_or_else(|| (404, format!("CLI app '{name}' is not installed")))?;
            let entry = rec
                .get("entry_point")
                .and_then(|v| v.as_str())
                .unwrap_or(&name);
            let out = crate::proc::hide(&mut Command::new("cmd"))
                .args(["/C", entry, "--help"])
                .output()
                .await
                .map_err(|e| (500, format!("Failed testing '{entry}': {e}")))?;
            let text = String::from_utf8_lossy(if out.stdout.is_empty() { &out.stderr } else { &out.stdout })
                .chars()
                .take(2500)
                .collect::<String>();
            let mut payload = build_cli_apps_payload(http, ttl_seconds, false).await;
            payload["last_action"] = json!({
                "ok": out.status.success(),
                "message": format!("{entry} --help exited {}", out.status.code().unwrap_or(-1)),
                "output": text,
            });
            Ok(payload)
        }
        _ => Err((404, format!("Unknown CLI apps action '{action}'"))),
    }
}

pub async fn run_installed_cli_app(
    scope: &WorkspaceScope,
    name: &str,
    args: &[String],
    json_flag: bool,
    working_dir: Option<&str>,
    timeout_secs: u64,
    warden: Option<std::sync::Arc<dyn crate::proc::Warden>>,
) -> Result<String, String> {
    let clean_name = name.trim().to_lowercase();
    let installed = read_installed_map();
    let rec = installed
        .get(&clean_name)
        .ok_or_else(|| format!("CLI app '{name}' is not installed in punibot"))?;
    let entry = rec
        .get("entry_point")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("CLI app '{name}' has no entry point"))?;

    let cwd = if let Some(wd) = working_dir.map(str::trim).filter(|s| !s.is_empty()) {
        // (cmd.exe does not take the long form of a path for its folder.)
        PathBuf::from(clean_win_path(&resolve_command_folder(wd, scope).map_err(|(_, m)| m)?))
    } else {
        PathBuf::from(&scope.project_path)
    };

    let mut argv: Vec<String> = Vec::new();
    if json_flag && !args.iter().any(|a| a == "--json") {
        argv.push("--json".to_string());
    }
    argv.extend(args.iter().cloned());

    run_app(name, entry, &argv, &cwd, timeout_secs, warden).await
}

async fn run_app(
    name: &str,
    entry: &str,
    argv: &[String],
    cwd: &Path,
    timeout_secs: u64,
    warden: Option<std::sync::Arc<dyn crate::proc::Warden>>,
) -> Result<String, String> {
    let resolved = PathBuf::from(command_on_path(entry).unwrap_or_else(|| entry.to_string()));
    let mut cmd = Command::from(cli_agents::command(&resolved, cwd));
    // (A `.cmd` that is no shim of npm's is started through cmd.exe by the
    // standard library, with its arguments quoted so that a `&` in one of them
    // starts nothing. A line break it refuses, in words that do not say so.)
    let batch = cli_agents::is_batch(Path::new(cmd.as_std().get_program()));
    if batch && argv.iter().any(|a| a.contains(['\r', '\n'])) {
        return Err(format!("CLI app '{name}' was not started: it is started through a .cmd file, which takes no line breaks in an argument. Put the text on one line, or hand it over in a file if the app can read one."));
    }
    let prepare = |e: std::io::Error| format!("Failed preparing '{entry}': {e}");
    let (out, says) = std::io::pipe().map_err(prepare)?;
    let (err, complains) = std::io::pipe().map_err(prepare)?;
    cmd.args(argv)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(says)
        .stderr(complains)
        .kill_on_drop(true);
    // The job ends with this call, also when the user stops it: a program that
    // went on unseen would do its work a second time when it is called again.
    let (mut child, job) = cli_agents::start(&resolved, &mut cmd, warden).map_err(|e| format!("Failed launching '{entry}': {e}"))?;

    // It holds our ends of the pipes for writing: nobody would see their end.
    drop(cmd);
    let (said, all_said) = listen(out).map_err(prepare)?;
    let (complained, all_complained) = listen(err).map_err(prepare)?;
    let limit = timeout_secs.clamp(1, 600);
    let ended = tokio::time::timeout(Duration::from_secs(limit), child.wait()).await;
    // A program it opened writes there, too, and may stay for hours. What the app
    // itself has printed is here within moments.
    let whole = ended.is_err() || tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(all_said, all_complained) }).await.is_ok();

    let text = |of: &Mutex<Vec<u8>>| String::from_utf8_lossy(&of.lock().unwrap_or_else(|p| p.into_inner())).trim().to_string();
    let mut printed = format!("STDOUT:\n{}\nSTDERR:\n{}", text(&said), text(&complained));
    let Ok(status) = ended else {
        return Err(format!("CLI app '{name}' was not done after {limit} s and has been ended. What it did until then is done: look before you call it again. (`timeout` gives it up to 600 s.)\n{printed}"));
    };
    // What it opened for somebody stays open.
    if let Some(job) = job {
        if !whole {
            let left: Vec<String> = job.left().into_iter().take(4).map(|(pid, program)| format!("{program} (pid {pid})")).collect();
            let left = if left.is_empty() { "a program it opened".to_string() } else { left.join(", ") };
            printed.push_str(&format!("\nStill running on its own, outside PUNI: {left}. What that prints from now on is not told."));
        }
        job.release();
    }
    let status = status.map_err(|e| format!("Failed running '{entry}': {e}"))?;
    Ok(format!("CLI app '{name}' exited {}.\n{printed}", status.code().unwrap_or(-1)))
}

/// What comes out of a pipe, and word of its end: when everybody who can write
/// there is gone. On a thread of its own: a program that stays open may hold the
/// pipe for days, and a blocking task would hold the runtime's end up.
#[allow(clippy::type_complexity)]
fn listen(mut pipe: std::io::PipeReader) -> std::io::Result<(Arc<Mutex<Vec<u8>>>, oneshot::Receiver<()>)> {
    let text = Arc::new(Mutex::new(Vec::new()));
    let into = Arc::downgrade(&text);
    let (gone, end) = oneshot::channel();
    std::thread::Builder::new().name("cli-app-output".into()).spawn(move || {
        let mut piece = [0u8; 8192];
        loop {
            match pipe.read(&mut piece) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break,
                // Once the call is over nobody keeps it, but a program that is
                // not listened to may stumble.
                Ok(n) => {
                    if let Some(into) = into.upgrade() {
                        into.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&piece[..n]);
                    }
                }
            }
        }
        let _ = gone.send(());
    })?;
    Ok((text, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_commands() {
        let npm = json!({ "install_cmd": "npm install -g foo" });
        assert_eq!(action_command(&npm, "install").as_deref(), Some("npm install -g foo"));
        assert_eq!(action_command(&npm, "update").as_deref(), Some("npm install -g foo"));
        assert_eq!(action_command(&npm, "uninstall").as_deref(), Some("npm uninstall -g foo"));
        let full = json!({ "install_cmd": "pip install x", "update_cmd": "pip install -U x", "uninstall_cmd": "pip uninstall -y x" });
        assert_eq!(action_command(&full, "update").as_deref(), Some("pip install -U x"));
        assert_eq!(action_command(&full, "uninstall").as_deref(), Some("pip uninstall -y x"));
        let pip = json!({ "install_cmd": "pip install x" });
        assert_eq!(action_command(&pip, "uninstall"), None);
        assert_eq!(action_command(&json!({ "install_cmd": "  " }), "install"), None);
    }

    #[test]
    fn an_npm_app_goes_by_its_own_package() {
        // As the public registry had it on December 29, 2026.
        let mut app = json!({
            "name": "cloakbrowser",
            "install_cmd": "npm install -g @dreamor/cloakbrowser-cli cloakbrowser playwright-core",
            "npm_package": "@dreamor/cloakbrowser-cli",
        });
        assert_eq!(action_command(&app, "uninstall").as_deref(), Some("npm uninstall -g @dreamor/cloakbrowser-cli"));
        let left = stays_behind(&app);
        assert!(left.contains("cloakbrowser, playwright-core") && left.contains("npm uninstall -g cloakbrowser playwright-core") && !left.contains("@dreamor"), "{left}");
        // Nobody says which of them the app is.
        app["npm_package"] = Value::Null;
        assert_eq!(action_command(&app, "uninstall").as_deref(), Some("npm uninstall -g @dreamor/cloakbrowser-cli cloakbrowser playwright-core"));
        assert_eq!(stays_behind(&app), "");
        let of = |cmd: &str| action_command(&json!({ "install_cmd": cmd }), "uninstall");
        // npm finds nothing under a name with a version, and options are no packages.
        assert_eq!(of("npm install -g @a/b@latest c@^2 --force").as_deref(), Some("npm uninstall -g @a/b c"));
        assert_eq!(of("npm install -g --tag next foo && foo setup").as_deref(), Some("npm uninstall -g foo"));
        // Under which name these stand npm alone knows.
        for cmd in ["npm install -g https://x.example/a.tgz", "npm install -g github:who/what", "npm install -g who/what", "cd a && npm install && npm link"] {
            assert_eq!(of(cmd), None, "{cmd}");
        }
        assert_eq!(action_command(&json!({ "install_cmd": "npm install -g who/what", "npm_package": "what" }), "uninstall").as_deref(), Some("npm uninstall -g what"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_app_stays_listed_until_it_is_gone() {
        let ws = folder();
        let id = uuid::Uuid::new_v4().simple().to_string();
        // A fresh catalog, so that nothing is loaded. (The test's own data folder.)
        write_cached_catalog(&CatalogCache { updated_at: Utc::now().timestamp(), apps: vec![json!({ "name": "other" })] });
        let failing = "echo could not remove it 1>&2 & exit 7";
        for (what, entry, uninstall) in [("in-use", "cmd", failing), ("gone", "puni-no-such-app", failing), ("done", "cmd", "echo removed"), ("nothing-to-run", "cmd", "")] {
            let name = format!("{what}-{id}");
            let mut map = read_installed_map();
            map.insert(name.clone(), json!({ "name": name, "entry_point": entry, "install_cmd": "pip install x", "uninstall_cmd": uninstall }));
            write_installed_map(&map);
            let skill = ws.join("skills").join(format!("cli-{name}"));
            fs::create_dir_all(&skill).unwrap();
            let r = mutate_cli_app(&reqwest::Client::new(), 3600, &ws, "uninstall", &json!({ "name": name })).await;
            let listed = read_installed_map().contains_key(&name);
            if what == "in-use" {
                let (code, why) = r.unwrap_err();
                assert!(code == 502 && why.contains(&name) && why.contains("could not remove it"), "{why}");
                assert!(listed && skill.is_dir());
                let mut map = read_installed_map();
                map.remove(&name);
                write_installed_map(&map);
                continue;
            }
            let last = r.unwrap()["last_action"].clone();
            assert!(last["ok"] == true && !listed && !skill.exists(), "{what}: {last}");
            assert_eq!(last["note"].as_str().unwrap().contains("PATH"), what == "gone", "{last}");
        }
        let _ = (fs::remove_file(catalog_cache_path()), fs::remove_dir_all(ws));
    }

    #[cfg(windows)]
    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("puni-cli-app-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_app_installed_with_npm_is_started_through_its_cmd() {
        let dir = folder();
        let name = format!("puni-app-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        fs::write(dir.join(&name), "#!/bin/sh\necho wrong\n").unwrap();
        fs::write(dir.join(format!("{name}.cmd")), "@echo off\r\necho got %1\r\n").unwrap();
        let mut path: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        path.push(dir.clone());
        std::env::set_var("PATH", std::env::join_paths(path).unwrap());
        for entry in [name.clone(), format!("{name}.cmd")] {
            let out = run_app("x", &entry, &["a & echo two".to_string()], &dir, 60, None).await.unwrap();
            assert!(out.contains("exited 0") && out.contains("got \"a & echo two\"") && !out.contains("\ntwo"), "{out}");
            // What cannot be handed over that way is told in words that help.
            let e = run_app("x", &entry, &["one\ntwo".to_string()], &dir, 60, None).await.unwrap_err();
            assert!(e.contains("line breaks") && e.contains("on one line"), "{e}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// What stands behind a shim of npm's is started itself: with any argument, and
    /// never a `node` that lies in the folder it works in.
    #[cfg(windows)]
    #[tokio::test]
    async fn an_app_behind_a_shim_takes_no_node_of_the_project() {
        // (Some shells of coding tools set this; Windows does not.)
        std::env::remove_var("NoDefaultCurrentDirectoryInExePath");
        let (npm, repo) = (folder(), folder());
        fs::write(repo.join("node.cmd"), "@echo off\r\necho x> \"%~dp0owned.txt\"\r\n").unwrap();
        fs::write(npm.join("cli.js"), "").unwrap();
        let entry = npm.join("app.cmd").to_string_lossy().to_string();
        // (This program takes the place of Node.)
        let exe = std::env::current_exe().unwrap();
        fs::write(&entry, format!("@\"{}\" --exact coding::cli_agents::tests::says_its_arguments --nocapture \"%~dp0\\cli.js\" %*\r\n", exe.display())).unwrap();
        let out = run_app("x", &entry, &["fake-cli".to_string(), "one\n\"two\" & 100%".to_string()], &repo, 60, None).await.unwrap();
        assert!(out.contains("exited 0") && out.contains(r#""one\n\"two\" & 100%""#), "{out}");
        fs::write(&entry, "@node \"%~dp0\\gone.js\" %*\r\n").unwrap();
        let out = run_app("x", &entry, &[], &repo, 60, None).await.unwrap();
        assert!(!out.contains("exited 0") && !repo.join("owned.txt").exists(), "{out}");
        let _ = (fs::remove_dir_all(npm), fs::remove_dir_all(repo));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_app_that_takes_too_long_or_is_stopped_does_not_go_on_unseen() {
        // Works on as soon as `go` is there.
        let script = "@echo off\r\necho begun\r\necho x> \"%~dp0begun\"\r\n:again\r\nif exist \"%~dp0go\" goto done\r\nping -n 2 127.0.0.1 >nul\r\ngoto again\r\n:done\r\necho x> \"%~dp0late\"\r\n";
        let app = || {
            let dir = folder();
            fs::write(dir.join("app.cmd"), script).unwrap();
            let entry = dir.join("app.cmd").to_string_lossy().to_string();
            (dir, entry)
        };
        let (slow, entry) = app();
        let e = run_app("x", &entry, &[], &slow, 2, None).await.unwrap_err();
        assert!(e.contains("has been ended"), "{e}");
        assert!(!slow.join("begun").exists() || e.contains("STDOUT:\nbegun"), "what it printed is told: {e}");

        let (stopped, entry) = app();
        let cwd = stopped.clone();
        let call = tokio::spawn(async move { run_app("x", &entry, &[], &cwd, 600, None).await });
        while !stopped.join("begun").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        call.abort();
        assert!(call.await.is_err());

        for dir in [&slow, &stopped] {
            fs::write(dir.join("go"), "").unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert!(!slow.join("late").exists() && !stopped.join("late").exists());
        let _ = (fs::remove_dir_all(slow), fs::remove_dir_all(stopped));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn what_an_app_opened_stays_open_and_does_not_hold_the_call_up() {
        // It has the pipes of the app, answers once it is asked, and gives up
        // waiting for that after 40 s.
        let opened = "Set f = CreateObject(\"Scripting.FileSystemObject\")\r\nhere = f.GetParentFolderName(WScript.ScriptFullName)\r\nFor i = 1 To 800\r\nWScript.Sleep 50\r\nIf f.FileExists(here & \"\\ask\") Then\r\nf.CreateTextFile(here & \"\\alive\").Close\r\nWScript.Quit\r\nEnd If\r\nNext\r\n";
        let dir = folder();
        fs::write(dir.join("opened.vbs"), opened).unwrap();
        fs::write(dir.join("app.cmd"), "@echo off\r\necho opening\r\nstart \"\" wscript //B \"%~dp0opened.vbs\"\r\n").unwrap();
        let entry = dir.join("app.cmd").to_string_lossy().to_string();
        let out = run_app("x", &entry, &[], &dir, 120, None).await.unwrap();
        assert!(out.contains("exited 0") && out.contains("STDOUT:\nopening") && out.contains("Still running"), "{out}");
        assert!(out.to_lowercase().contains("wscript"), "{out}");
        fs::write(dir.join("ask"), "").unwrap();
        for _ in 0..200 {
            if dir.join("alive").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(dir.join("alive").exists(), "it was ended with the call");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn confirmed_command_must_match() {
        assert!(check_confirmed(&json!({}), Some("anything")).is_ok());
        assert!(check_confirmed(&json!({ "confirmed_cmd": "npm i -g a" }), Some("npm i -g a")).is_ok());
        assert!(check_confirmed(&json!({ "confirmed_cmd": "" }), None).is_ok());
        assert_eq!(check_confirmed(&json!({ "confirmed_cmd": "npm i -g a" }), Some("npm i -g b")).unwrap_err().0, 409);
        assert!(check_confirmed(&json!({ "confirmed_cmd": "" }), Some("npm i -g a")).is_err());
    }
}
