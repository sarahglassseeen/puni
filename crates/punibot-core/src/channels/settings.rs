//! Channel manifests (`assets/channel_manifests.json`, generated from
//! nanobot's per-channel `manifest.py`, without the settings PUNI has no use for)
//! and helpers for the settings page.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

use crate::assets::CHANNEL_MANIFESTS_JSON;
use crate::state::AppState;

#[derive(Debug, Clone, Deserialize)]
pub struct ChannelFieldManifest {
    pub key: String,
    /// Path inside `channels.<name>`; dots address nested objects.
    pub field: String,
    /// `string`, `secret`, `bool`, `int`, `float`, `enum`, `list`, `json`.
    pub kind: String,
    #[serde(default)]
    pub choices: Vec<String>,
    #[serde(default)]
    pub default: Option<Value>,
    pub default_value: Option<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChannelManifest {
    pub name: String,
    pub display_name: String,
    #[serde(default)]
    pub default_enabled: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub settings_visible: bool,
    #[serde(default)]
    pub official_url: String,
    #[serde(default)]
    pub fields: Vec<ChannelFieldManifest>,
    #[serde(default)]
    pub required_fields: Vec<String>,
    /// Each entry is satisfied by one of its alternatives (a list of fields
    /// that must all be set), e.g. Matrix: `password` or `accessToken` +
    /// `deviceId`.
    #[serde(default)]
    pub requirements: Vec<Vec<Vec<String>>>,
}

fn default_true() -> bool {
    true
}

pub fn all_channel_manifests() -> Vec<ChannelManifest> {
    serde_json::from_str(CHANNEL_MANIFESTS_JSON).unwrap_or_default()
}

pub fn manifest(name: &str) -> Option<ChannelManifest> {
    all_channel_manifests().into_iter().find(|m| m.name == name)
}

impl ChannelFieldManifest {
    /// The default as text, for showing in an empty field.
    pub fn default_text(&self) -> String {
        if let Some(d) = &self.default_value {
            return d.clone();
        }
        match &self.default {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(v) => v.to_string(),
        }
    }
}

/// The value at a dotted path.
pub fn get_field<'a>(section: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    if let Some(v) = section.get(path) {
        return Some(v);
    }
    let mut parts = path.split('.');
    let mut cur = section.get(parts.next()?)?;
    for p in parts {
        cur = cur.get(p)?;
    }
    Some(cur)
}

/// Set (or with `None` remove) the value at a dotted path, creating
/// nested objects.
pub fn set_field(section: &mut Map<String, Value>, path: &str, value: Option<Value>) {
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() == 1 {
        match value {
            Some(v) => {
                section.insert(path.to_string(), v);
            }
            None => {
                section.remove(path);
            }
        }
        return;
    }
    let mut cur = section;
    for p in &parts[..parts.len() - 1] {
        let entry = cur.entry(p.to_string()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        cur = entry.as_object_mut().unwrap();
    }
    let last = parts[parts.len() - 1];
    match value {
        Some(v) => {
            cur.insert(last.to_string(), v);
        }
        None => {
            cur.remove(last);
        }
    }
}

/// A field's value as editable text.
pub fn field_text(section: &Map<String, Value>, f: &ChannelFieldManifest) -> String {
    match get_field(section, &f.field) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) if f.kind == "list" => a.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect::<Vec<_>>().join(", "),
        Some(v) if f.kind == "json" => serde_json::to_string_pretty(v).unwrap_or_default(),
        Some(v) => v.to_string(),
    }
}

/// Parse edited text for a field kind. Empty text removes the field.
pub fn parse_field(kind: &str, text: &str) -> Result<Option<Value>, String> {
    let t = text.trim();
    if t.is_empty() {
        return Ok(None);
    }
    Ok(Some(match kind {
        "bool" => json!(matches!(t.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")),
        "int" => json!(t.parse::<i64>().map_err(|_| format!("'{t}' is not a whole number"))?),
        "float" => json!(t.parse::<f64>().map_err(|_| format!("'{t}' is not a number"))?),
        "list" => json!(t.split([',', '\n']).map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>()),
        "json" => serde_json::from_str(t).map_err(|e| format!("invalid JSON: {e}"))?,
        _ => json!(t),
    }))
}

fn present(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Bool(b)) => *b,
        Some(_) => true,
    }
}

/// Fields still missing before the channel can start (one entry per unmet
/// requirement, alternatives joined with " or ").
pub fn missing_requirements(m: &ChannelManifest, section: &Map<String, Value>) -> Vec<String> {
    let reqs: Vec<Vec<Vec<String>>> = if m.requirements.is_empty() {
        m.required_fields.iter().map(|f| vec![vec![f.clone()]]).collect()
    } else {
        m.requirements.clone()
    };
    reqs.into_iter()
        .filter(|alts| !alts.iter().any(|group| group.iter().all(|f| present(get_field(section, f)))))
        .map(|alts| alts.iter().map(|g| g.join(" + ")).collect::<Vec<_>>().join(" or "))
        .collect()
}

/// Check credentials with the platform (Settings → Check).
pub async fn verify(state: &Arc<AppState>, name: &str, section: Map<String, Value>) -> Result<String, String> {
    let factory = super::driver(name).ok_or_else(|| format!("punibot cannot run the '{name}' channel yet"))?;
    if let Some(m) = manifest(name) {
        let missing = missing_requirements(&m, &section);
        if !missing.is_empty() {
            return Err(format!("Missing: {}", missing.join(", ")));
        }
    }
    let cfg = state.config.read().await.clone();
    let ctx = super::ChannelContext::new(state.clone(), name, section, &cfg);
    factory.verify(&ctx).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_fields_and_requirements() {
        let mut s = Map::new();
        set_field(&mut s, "dm.policy", Some(json!("open")));
        set_field(&mut s, "dm.allowFrom", parse_field("list", "a, b\nc").unwrap());
        assert_eq!(get_field(&s, "dm.policy"), Some(&json!("open")));
        assert_eq!(s["dm"]["allowFrom"], json!(["a", "b", "c"]));
        set_field(&mut s, "dm.policy", None);
        assert!(get_field(&s, "dm.policy").is_none());
        let m = manifest("matrix").unwrap();
        let mut sec = Map::new();
        sec.insert("homeserver".into(), json!("https://m.org"));
        sec.insert("userId".into(), json!("@a:m.org"));
        assert_eq!(missing_requirements(&m, &sec), vec!["password or accessToken + deviceId".to_string()]);
        sec.insert("accessToken".into(), json!("t"));
        sec.insert("deviceId".into(), json!("D"));
        assert!(missing_requirements(&m, &sec).is_empty());
        assert!(parse_field("int", "x").is_err());
    }

    /// A setting that is offered does something: the driver asks for it by its name,
    /// or the core does. (Fourteen of nanobot's did nothing here.)
    #[test]
    fn every_field_is_read() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap_or_default().split("#[cfg(test)]").next().unwrap_or("").to_string();
        let (core, drivers) = (crates.join("punibot-core/src/channels"), crates.join("punibot-channels/src"));
        let shared = read(core.join("mod.rs")) + &read(core.join("relay.rs"));
        for m in all_channel_manifests() {
            // (There is no driver for WhatsApp as a linked device, only one that says so.)
            if m.name == "whatsapp" || m.fields.is_empty() {
                continue;
            }
            let mut code = read(drivers.join(format!("{}.rs", m.name)));
            for f in std::fs::read_dir(drivers.join(&m.name)).into_iter().flatten().flatten() {
                code.push_str(&read(f.path()));
            }
            assert!(!code.is_empty(), "{}", m.name);
            for f in &m.fields {
                let name = format!("\"{}\"", f.field);
                assert!(code.contains(&name) || shared.contains(&name), "{}: nobody reads {name}", m.name);
            }
        }
    }
}
