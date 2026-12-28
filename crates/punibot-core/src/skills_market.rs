use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::workspaces::skills_payload;

const SKILLS_SH_SEARCH: &str = "https://skills.sh/api/search";
const SKILLS_SH_TRENDING: &str = "https://skills.sh/api/skills/trending/0";
const SKILLHUB_SEARCH: &str = "https://api.skillhub.cn/api/v1/search";
const SKILLHUB_TRENDING: &str = "https://api.skillhub.cn/api/v1/showcase/trending";
const SKILLHUB_BASE: &str = "https://api.skillhub.cn";
const ORIGIN_FILE: &str = ".punibot-origin.json";

fn npx_available() -> bool {
    let probe = crate::proc::hide_std(&mut std::process::Command::new("cmd"))
        .args(["/C", "where npx"])
        .output();
    probe.is_ok_and(|o| o.status.success())
}

fn installed_skill_map(workspace: &Path) -> HashMap<String, Option<(String, String)>> {
    let mut map = HashMap::new();
    let skills_dir = workspace.join("skills");
    let Ok(rd) = fs::read_dir(&skills_dir) else {
        return map;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.is_dir() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()).map(ToString::to_string) else {
            continue;
        };
        let mut origin_info = None;
        for fname in [ORIGIN_FILE, ".nanobot-origin.json"] {
            if let Ok(raw) = fs::read_to_string(p.join(fname)) {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    let prov = v.get("provider").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let src = v.get("source").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    origin_info = Some((prov, src));
                    break;
                }
            }
        }
        map.insert(name, origin_info);
    }
    map
}

fn map_skills_sh_row(
    row: &Value,
    installed: &HashMap<String, Option<(String, String)>>,
    rank: Option<usize>,
    npx_ok: bool,
) -> Option<Value> {
    let source = row.get("source").and_then(|v| v.as_str())?;
    let skill_id = row.get("skillId").and_then(|v| v.as_str())?;
    let display = row
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(skill_id);
    let installs = row.get("installs").and_then(|v| v.as_u64()).unwrap_or(0);
    let is_inst = installed.contains_key(skill_id);
    let mut obj = json!({
        "id": format!("{source}/{skill_id}"),
        "skill_id": skill_id,
        "name": display,
        "source": source,
        "provider": "skills_sh",
        "installs": installs,
        "url": format!("https://skills.sh/{source}/{skill_id}"),
        "installed": is_inst,
        "installation_status": if is_inst { "installed" } else { "available" },
        "install_supported": npx_ok,
        "metric": if rank.is_some() { "installs_24h" } else { "installs_total" },
    });
    if let Some(r) = rank {
        obj["rank"] = json!(r);
    }
    Some(obj)
}

fn map_skillhub_row(
    row: &Value,
    installed: &HashMap<String, Option<(String, String)>>,
    rank: Option<usize>,
) -> Option<Value> {
    let skill_id = row.get("slug").and_then(|v| v.as_str())?;
    let display = row
        .get("displayName")
        .or_else(|| row.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(skill_id);
    let handle = row
        .pointer("/namespace/handle")
        .or_else(|| row.get("owner_name"))
        .or_else(|| row.get("ownerName"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("community");
    let installs = row.get("installs").and_then(|v| v.as_u64()).unwrap_or(0);
    let downloads = row.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0);
    let version = row.get("version").and_then(|v| v.as_str()).unwrap_or("");
    let is_inst = installed.contains_key(skill_id);
    let mut obj = json!({
        "id": format!("skillhub:{skill_id}"),
        "skill_id": skill_id,
        "name": display,
        "source": format!("@{handle}/{skill_id}"),
        "provider": "skillhub",
        "installs": installs,
        "downloads": downloads,
        "url": format!("https://skillhub.cn/skills/{}/{skill_id}", urlencoding::encode(handle)),
        "installed": is_inst,
        "installation_status": if is_inst { "installed" } else { "available" },
        "install_supported": true,
        "metric": "installs_total",
        "version": version,
        "verified": row.pointer("/publisher/verified").and_then(|v| v.as_bool()).unwrap_or(false),
        "description": row.get("description").or_else(|| row.get("summary")).and_then(|v| v.as_str()).unwrap_or(""),
    });
    if let Some(r) = rank {
        obj["rank"] = json!(r);
    }
    Some(obj)
}

pub async fn trending(http: &reqwest::Client, workspace: &Path, provider: &str) -> Result<Value, (u16, String)> {
    let installed = installed_skill_map(workspace);
    let npx_ok = npx_available();
    let mut out = Vec::new();
    let mut any_ok = false;

    if provider == "all" || provider == "skills_sh" {
        if let Ok(r) = http.get(SKILLS_SH_TRENDING).send().await {
            if let Ok(v) = r.json::<Value>().await {
                any_ok = true;
                let mut seen = HashSet::new();
                if let Some(arr) = v.get("skills").and_then(|x| x.as_array()) {
                    for (idx, row) in arr.iter().enumerate() {
                        if let Some(mapped) = map_skills_sh_row(row, &installed, Some(idx + 1), npx_ok) {
                            let id = mapped["id"].as_str().unwrap_or("").to_string();
                            if seen.insert(id) {
                                out.push(mapped);
                                if out.len() >= 12 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if provider == "all" || provider == "skillhub" {
        if let Ok(r) = http.get(SKILLHUB_TRENDING).send().await {
            if let Ok(v) = r.json::<Value>().await {
                any_ok = true;
                let rows = v
                    .get("skills")
                    .or_else(|| v.pointer("/data/skills"))
                    .or_else(|| v.get("data"))
                    .or_else(|| v.get("results"))
                    .and_then(|x| x.as_array());
                if let Some(arr) = rows {
                    for (idx, row) in arr.iter().take(12).enumerate() {
                        if let Some(mapped) = map_skillhub_row(row, &installed, Some(idx + 1)) {
                            out.push(mapped);
                        }
                    }
                }
            }
        }
    }

    if !any_ok {
        return Err((502, "Skill marketplaces are temporarily unavailable".to_string()));
    }
    Ok(json!({
        "skills": out,
        "period": if provider == "all" { "mixed" } else { "24h" },
        "provider": provider,
        "install_supported": npx_ok || provider != "skills_sh",
    }))
}

pub async fn search(http: &reqwest::Client, workspace: &Path, query: &str, provider: &str) -> Result<Value, (u16, String)> {
    let q = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if q.len() < 2 {
        return Err((400, "Search query must contain at least 2 characters".to_string()));
    }
    let installed = installed_skill_map(workspace);
    let npx_ok = npx_available();
    let mut out = Vec::new();
    let mut any_ok = false;

    if provider == "all" || provider == "skills_sh" {
        if let Ok(r) = http.get(SKILLS_SH_SEARCH).query(&[("q", q.as_str()), ("limit", "20")]).send().await {
            if let Ok(v) = r.json::<Value>().await {
                any_ok = true;
                if let Some(arr) = v.get("skills").and_then(|x| x.as_array()) {
                    for row in arr {
                        if let Some(mapped) = map_skills_sh_row(row, &installed, None, npx_ok) {
                            out.push(mapped);
                        }
                    }
                }
            }
        }
    }

    if provider == "all" || provider == "skillhub" {
        if let Ok(r) = http.get(SKILLHUB_SEARCH).query(&[("q", q.as_str()), ("limit", "20")]).send().await {
            if let Ok(v) = r.json::<Value>().await {
                any_ok = true;
                let rows = v
                    .get("skills")
                    .or_else(|| v.pointer("/data/skills"))
                    .or_else(|| v.get("data"))
                    .or_else(|| v.get("results"))
                    .and_then(|x| x.as_array());
                if let Some(arr) = rows {
                    for row in arr {
                        if let Some(mapped) = map_skillhub_row(row, &installed, None) {
                            out.push(mapped);
                        }
                    }
                }
            }
        }
    }

    if !any_ok {
        return Err((502, "Skill marketplace search is temporarily unavailable".to_string()));
    }
    Ok(json!({
        "query": q,
        "skills": out,
        "provider": provider,
        "install_supported": npx_ok || provider != "skills_sh",
    }))
}

pub async fn install_skill(
    http: &reqwest::Client,
    workspace: &Path,
    disabled_skills: &[String],
    params: &Value,
) -> Result<Value, (u16, String)> {
    let provider = params.get("provider").and_then(|v| v.as_str()).unwrap_or("skills_sh");
    let source = params.get("source").and_then(|v| v.as_str()).unwrap_or("").trim();
    let skill_id = params
        .get("skill")
        .or_else(|| params.get("skill_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if skill_id.is_empty() || skill_id.contains("..") || skill_id.contains('/') || skill_id.contains('\\') {
        return Err((400, "Invalid skill name".to_string()));
    }

    let skills_root = workspace.join("skills");
    let _ = fs::create_dir_all(&skills_root);
    let target = skills_root.join(skill_id);
    if target.exists() {
        return Err((409, format!("Skill '{skill_id}' already exists in workspace.")));
    }

    if provider == "skillhub" {
        let ver_resp = http
            .get(format!("{SKILLHUB_BASE}/api/v1/skills/{}", urlencoding::encode(skill_id)))
            .send()
            .await
            .map_err(|e| (502, e.to_string()))?;
        let ver_json: Value = ver_resp.json().await.map_err(|e| (502, e.to_string()))?;
        let version = params
            .get("version")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| ver_json.pointer("/latestVersion/version").and_then(|v| v.as_str()))
            .ok_or_else(|| (502, "Missing SkillHub skill version".to_string()))?;

        let dl_resp = http
            .get(format!("{SKILLHUB_BASE}/api/v1/download"))
            .query(&[("slug", skill_id), ("version", version)])
            .send()
            .await
            .map_err(|e| (502, e.to_string()))?;
        if !dl_resp.status().is_success() {
            return Err((502, format!("SkillHub download failed ({})", dl_resp.status().as_u16())));
        }
        let bytes = dl_resp.bytes().await.map_err(|e| (502, e.to_string()))?;
        extract_zip_safely(&bytes, &target).map_err(|e| (502, e))?;
        let origin = json!({ "provider": "skillhub", "skill_id": skill_id, "version": version });
        let _ = fs::write(target.join(ORIGIN_FILE), origin.to_string());
    } else {
        if source.is_empty() {
            return Err((400, "Missing skill source repository".to_string()));
        }
        if !is_plain(source) || !is_plain(skill_id) {
            return Err((400, format!("'{skill_id}' from '{source}' was not installed: its name holds characters no skill needs")));
        }
        let temp_root = std::env::temp_dir().join(format!("punibot-skill-{}", uuid::Uuid::new_v4().simple()));
        let _ = fs::create_dir_all(&temp_root);
        let output = crate::proc::hide(&mut Command::new("cmd"))
            .arg("/C")
            .args(skills_cli_args(source, skill_id))
            .current_dir(&temp_root)
            .output()
            .await
            .map_err(|e| (500, format!("Failed running npx skills CLI: {e}")))?;

        let copied = copy_installed_skill(&temp_root, &target, skill_id);
        let _ = fs::remove_dir_all(&temp_root);
        if !output.status.success() && !copied {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err((502, format!("Failed installing skill '{skill_id}': {err}")));
        }
        if !copied {
            return Err((502, format!("npx succeeded but skill directory '{skill_id}' was not produced")));
        }
        let origin = json!({ "provider": "skills_sh", "source": source, "skill_id": skill_id });
        let _ = fs::write(target.join(ORIGIN_FILE), origin.to_string());
    }

    let mut payload = skills_payload(workspace, disabled_skills);
    payload["installed"] = json!(true);
    payload["name"] = json!(skill_id);
    Ok(payload)
}

/// Whether a name out of the market can stand in a command line: cmd.exe reads
/// `a&calc` as two commands, and a name that begins with a dash is an option.
fn is_plain(name: &str) -> bool {
    !name.starts_with('-') && name.chars().all(|c| c.is_alphanumeric() || "-_./@:#".contains(c))
}

/// Arguments of the `skills` CLI that installs a skills.sh skill.
fn skills_cli_args<'a>(source: &'a str, skill_id: &'a str) -> [&'a str; 10] {
    ["npx", "-y", "skills", "add", source, "--skill", skill_id, "--agent", "openclaw", "-y"]
}

/// The command line `install_skill` runs for a skills.sh skill, to show
/// before installing. `None` for SkillHub, which downloads a zip instead.
pub fn install_command_line(provider: &str, source: &str, skill_id: &str) -> Option<String> {
    (provider != "skillhub").then(|| skills_cli_args(source.trim(), skill_id.trim()).join(" "))
}

pub fn delete_skill(workspace: &Path, disabled_skills: &[String], name: &str) -> Result<Value, (u16, String)> {
    let clean = name.trim();
    if clean.is_empty() || clean.contains("..") || clean.contains('/') || clean.contains('\\') {
        return Err((400, "Invalid skill name".to_string()));
    }
    let dir = workspace.join("skills").join(clean);
    if !dir.is_dir() {
        return Err((404, format!("Workspace skill '{clean}' not found (built-in skills cannot be deleted)")));
    }
    fs::remove_dir_all(&dir).map_err(|e| (500, format!("Failed deleting skill: {e}")))?;
    Ok(skills_payload(workspace, disabled_skills))
}

fn extract_zip_safely(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor).map_err(|e| format!("Invalid zip: {e}"))?;
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = entry.enclosed_name().map(PathBuf::from) else {
            continue;
        };
        let out_path = dest.join(rel);
        if entry.is_dir() {
            let _ = fs::create_dir_all(&out_path);
        } else {
            if let Some(p) = out_path.parent() {
                let _ = fs::create_dir_all(p);
            }
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            fs::write(&out_path, &buf).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn copy_installed_skill(temp_root: &Path, target: &Path, skill_id: &str) -> bool {
    let candidates = [
        temp_root.join(".openclaw").join("skills").join(skill_id),
        temp_root.join("skills").join(skill_id),
        temp_root.join(skill_id),
    ];
    for c in candidates {
        if c.is_dir() {
            return copy_dir_all(&c, target).is_ok();
        }
    }
    false
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst.join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_bring_a_command_along() {
        for ok in ["anthropics/skills", "https://github.com/a/b.git", "pdf-tools", "kế-toán_2"] {
            assert!(is_plain(ok), "{ok}");
        }
        for bad in ["a&calc", "a b", "a|b", "%PATH%", "a\"b", "--registry=x", "a^b", "a>b"] {
            assert!(!is_plain(bad), "{bad}");
        }
    }
}
