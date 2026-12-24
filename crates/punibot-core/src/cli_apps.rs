use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::config::data_dir;
use crate::state::WorkspaceScope;
use crate::workspaces::resolve_scoped_path;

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

fn command_on_path(cmd: &str) -> Option<String> {
    let clean = cmd.trim();
    if clean.is_empty() {
        return None;
    }
    let out = crate::proc::hide_std(std::process::Command::new("where").arg(clean)).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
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
            let cmd = str_field(app, "install_cmd")?;
            if cmd.contains("npm install -g ") {
                cmd.split_whitespace().last().map(|pkg| format!("npm uninstall -g {pkg}"))
            } else {
                None
            }
        }),
        _ => None,
    }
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
            if let Some(rec) = installed_map.get(&name) {
                let cmd = action_command(rec, "uninstall");
                check_confirmed(params, cmd.as_deref())?;
                if let Some(cmd) = cmd {
                    if let Ok(out) = crate::proc::hide(&mut Command::new("cmd")).args(["/C", &cmd]).output().await {
                        output = output_tail(&out, 4000);
                    }
                }
            }
            installed_map.remove(&name);
            write_installed_map(&installed_map);
            let _ = fs::remove_dir_all(workspace.join("skills").join(format!("cli-{name}")));
            let mut payload = build_cli_apps_payload(http, ttl_seconds, false).await;
            payload["last_action"] = json!({ "ok": true, "message": format!("Uninstalled '{name}'"), "output": output });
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
        resolve_scoped_path(wd, scope).map_err(|(_, m)| m)?
    } else {
        PathBuf::from(&scope.project_path)
    };

    let mut argv: Vec<String> = Vec::new();
    if json_flag && !args.iter().any(|a| a == "--json") {
        argv.push("--json".to_string());
    }
    argv.extend(args.iter().cloned());

    let resolved = command_on_path(entry).unwrap_or_else(|| entry.to_string());
    let mut cmd = if resolved.to_ascii_lowercase().ends_with(".cmd") || resolved.to_ascii_lowercase().ends_with(".bat") {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&resolved).args(&argv);
        c
    } else {
        let mut c = Command::new(&resolved);
        c.args(&argv);
        c
    };
    cmd.current_dir(&cwd);
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(0x08000000);
    }

    let output = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs.clamp(1, 600)),
        crate::proc::output(&mut cmd, warden),
    )
    .await
    .map_err(|_| format!("CLI app '{name}' timed out"))?
    .map_err(|e| format!("Failed launching '{entry}': {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(format!(
        "CLI app '{name}' exited {}.\nSTDOUT:\n{}\nSTDERR:\n{}",
        output.status.code().unwrap_or(-1),
        stdout.trim(),
        stderr.trim()
    ))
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
    fn confirmed_command_must_match() {
        assert!(check_confirmed(&json!({}), Some("anything")).is_ok());
        assert!(check_confirmed(&json!({ "confirmed_cmd": "npm i -g a" }), Some("npm i -g a")).is_ok());
        assert!(check_confirmed(&json!({ "confirmed_cmd": "" }), None).is_ok());
        assert_eq!(check_confirmed(&json!({ "confirmed_cmd": "npm i -g a" }), Some("npm i -g b")).unwrap_err().0, 409);
        assert!(check_confirmed(&json!({ "confirmed_cmd": "" }), Some("npm i -g a")).is_err());
    }
}
