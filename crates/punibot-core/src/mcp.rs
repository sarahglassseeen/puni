//! MCP client manager: connects the servers from `tools.mcpServers` and from
//! enabled Agent Plugins, exposes their tools (plus resources and prompts as
//! tools) to the agent, and keeps the connections alive.
//!
//! Ported from nanobot's `agent/tools/mcp.py`: tool names, descriptions,
//! schema normalization, `enabledTools`, `toolTimeout`, replay safety and the
//! Windows stdio command wrapping follow it. Transports live in
//! `mcp_transport.rs`, OAuth in `mcp_oauth.rs`.

use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, RwLock};

use crate::assets::MCP_PRESETS_JSON;
use crate::config::{data_dir, Config};
use crate::mcp_transport::{Client, ErrKind, HttpOptions, Notification, RpcError, StdioOptions};

const DEFAULT_TOOL_TIMEOUT: u64 = 30;
const CONNECT_TIMEOUT_HTTP: Duration = Duration::from_secs(30);
/// stdio servers started through npx/uvx may download packages first.
const CONNECT_TIMEOUT_STDIO: Duration = Duration::from_secs(90);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const PING_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TOOL_NAME: usize = 64;
const WINDOWS_SHELL_LAUNCHERS: [&str; 5] = ["npx", "npm", "pnpm", "yarn", "bunx"];

// ---------------------------------------------------------------------------
// Presets (assets/mcp_presets.json)

#[derive(Debug, Clone, Deserialize)]
pub struct McpPresetFieldDef {
    pub name: String,
    pub label: String,
    pub target: (String, String),
    #[serde(default = "default_true")]
    pub secret: bool,
    #[serde(default = "default_true")]
    pub required: bool,
    pub env_var: Option<String>,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub value_prefix: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpPresetDef {
    pub name: String,
    pub display_name: String,
    pub category: String,
    pub description: String,
    pub docs_url: String,
    pub transport: String,
    pub install_supported: bool,
    pub brand_domain: String,
    pub brand_color: String,
    pub server: Option<Value>,
    #[serde(default)]
    pub fields: Vec<McpPresetFieldDef>,
    #[serde(default)]
    pub requires: String,
    #[serde(default)]
    pub note: String,
}

pub fn load_preset_defs() -> Vec<McpPresetDef> {
    serde_json::from_str(MCP_PRESETS_JSON).unwrap_or_default()
}

/// The current value of a preset field in a configured server.
pub fn extract_field_value(srv: &Value, field: &McpPresetFieldDef) -> Option<String> {
    let (kind, key) = (&field.target.0, &field.target.1);
    let raw = match kind.as_str() {
        "env" => srv.get("env").and_then(|e| e.get(key)).and_then(Value::as_str).map(str::to_string),
        "header" => srv.get("headers").and_then(|h| h.get(key)).and_then(Value::as_str).map(str::to_string),
        "url" => srv.get("url").and_then(Value::as_str).map(str::to_string),
        "url_param" => srv.get("url").and_then(Value::as_str).and_then(|u| {
            let needle = format!("{key}=");
            u.split(['?', '&'])
                .find_map(|part| part.strip_prefix(&needle))
                .map(|v| urlencoding::decode(v).map(|c| c.into_owned()).unwrap_or_else(|_| v.to_string()))
        }),
        "arg" => srv.get("args").and_then(Value::as_array).and_then(|a| {
            let i = a.iter().position(|v| v.as_str() == Some(key.as_str()))?;
            a.get(i + 1).and_then(Value::as_str).map(str::to_string)
        }),
        _ => None,
    }?;
    Some(raw.strip_prefix(field.value_prefix.as_str()).unwrap_or(&raw).to_string())
}

/// Write one preset field value into a server config.
pub fn apply_field_to_server(srv: &mut Value, field: &McpPresetFieldDef, raw_val: &str) {
    let val = if field.value_prefix.is_empty() || raw_val.starts_with(&field.value_prefix) {
        raw_val.to_string()
    } else {
        format!("{}{raw_val}", field.value_prefix)
    };
    let (kind, key) = (&field.target.0, &field.target.1);
    let Some(obj) = srv.as_object_mut() else { return };
    match kind.as_str() {
        "env" | "header" => {
            let slot = obj.entry(if kind == "env" { "env" } else { "headers" }).or_insert_with(|| json!({}));
            if let Some(m) = slot.as_object_mut() {
                m.insert(key.clone(), json!(val));
            }
        }
        "url" => {
            obj.insert("url".to_string(), json!(val));
        }
        "url_param" => {
            let cur = obj.get("url").and_then(Value::as_str).unwrap_or("").to_string();
            let encoded = urlencoding::encode(&val).into_owned();
            let next = match reqwest::Url::parse(&cur) {
                Ok(mut u) => {
                    let kept: Vec<(String, String)> = u.query_pairs().filter(|(k, _)| k != key.as_str()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
                    u.set_query(None);
                    {
                        let mut q = u.query_pairs_mut();
                        for (k, v) in &kept {
                            q.append_pair(k, v);
                        }
                        q.append_pair(key, &val);
                    }
                    u.to_string()
                }
                Err(_) => {
                    let sep = if cur.contains('?') { '&' } else { '?' };
                    format!("{cur}{sep}{key}={encoded}")
                }
            };
            obj.insert("url".to_string(), json!(next));
        }
        "arg" => {
            let args = obj.entry("args").or_insert_with(|| json!([]));
            if let Some(arr) = args.as_array_mut() {
                match arr.iter().position(|v| v.as_str() == Some(key.as_str())) {
                    Some(i) if i + 1 < arr.len() => arr[i + 1] = json!(val),
                    Some(_) => arr.push(json!(val)),
                    None => {
                        arr.push(json!(key));
                        arr.push(json!(val));
                    }
                }
            }
        }
        _ => {}
    }
}

/// A server config for a preset with the user's field values filled in.
pub fn preset_server(preset: &McpPresetDef, values: &HashMap<String, String>) -> Value {
    let mut srv = preset.server.clone().unwrap_or_else(|| json!({ "type": preset.transport }));
    for field in &preset.fields {
        if let Some(v) = values.get(&field.name).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            apply_field_to_server(&mut srv, field, v);
        }
    }
    srv
}

/// Servers from pasted JSON: `{"mcpServers": {...}}` or a bare map.
pub fn parse_import(text: &str) -> Result<BTreeMap<String, Value>, String> {
    let v: Value = serde_json::from_str(text.trim().trim_start_matches('\u{feff}')).map_err(|e| format!("Invalid JSON: {e}"))?;
    let map = v.get("mcpServers").and_then(Value::as_object).or_else(|| v.as_object()).ok_or("No MCP servers found")?;
    let out: BTreeMap<String, Value> = map
        .iter()
        .filter(|(_, s)| s.is_object() && (s.get("command").is_some() || s.get("url").is_some()))
        .map(|(k, s)| (k.trim().to_string(), s.clone()))
        .filter(|(k, _)| !k.is_empty())
        .collect();
    if out.is_empty() {
        return Err("No MCP servers found".into());
    }
    Ok(out)
}

/// `~/.cursor/mcp.json`, if any.
pub fn cursor_config() -> Option<String> {
    let p = dirs::home_dir()?.join(".cursor").join("mcp.json");
    std::fs::read_to_string(p).ok()
}

// ---------------------------------------------------------------------------
// Names and schemas

/// `[^a-zA-Z0-9_-]` → `_`, then runs of `_` collapse.
fn sanitize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        let c = if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' };
        if c == '_' && out.ends_with('_') {
            continue;
        }
        out.push(c);
    }
    out
}

/// Names over 64 chars keep a prefix plus 8 hex chars of their SHA-1.
fn limit_tool_name(name: &str) -> String {
    if name.len() <= MAX_TOOL_NAME {
        return name.to_string();
    }
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, name.as_bytes());
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("{}_{}", &name[..MAX_TOOL_NAME - 9], &hex[..8])
}

pub fn tool_name(raw: &str) -> String {
    limit_tool_name(&sanitize_name(raw))
}

fn extract_nullable_branch(options: Option<&Value>) -> Option<Map<String, Value>> {
    let arr = options?.as_array()?;
    let mut non_null = Vec::new();
    let mut saw_null = false;
    for o in arr {
        let m = o.as_object()?;
        if m.get("type").and_then(Value::as_str) == Some("null") {
            saw_null = true;
        } else {
            non_null.push(m.clone());
        }
    }
    (saw_null && non_null.len() == 1).then(|| non_null.remove(0))
}

fn normalize_nullable(schema: &Map<String, Value>) -> Map<String, Value> {
    let mut n = schema.clone();
    if let Some(types) = n.get("type").and_then(Value::as_array).cloned() {
        let non_null: Vec<&Value> = types.iter().filter(|t| t.as_str() != Some("null")).collect();
        if types.iter().any(|t| t.as_str() == Some("null")) && non_null.len() == 1 {
            n.insert("type".into(), non_null[0].clone());
            n.insert("nullable".into(), json!(true));
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(branch) = extract_nullable_branch(n.get(key)) {
            n.remove(key);
            for (k, v) in branch {
                n.insert(k, v);
            }
            n.insert("nullable".into(), json!(true));
            break;
        }
    }
    for key in ["properties", "$defs"] {
        if let Some(props) = n.get(key).and_then(Value::as_object).cloned() {
            let mapped: Map<String, Value> = props
                .into_iter()
                .map(|(k, v)| {
                    let v = match v {
                        Value::Object(m) => Value::Object(normalize_nullable(&m)),
                        other => other,
                    };
                    (k, v)
                })
                .collect();
            n.insert(key.into(), Value::Object(mapped));
        }
    }
    if let Some(Value::Object(items)) = n.get("items").cloned() {
        n.insert("items".into(), Value::Object(normalize_nullable(&items)));
    }
    if n.get("type").and_then(Value::as_str) == Some("object") {
        n.entry("properties").or_insert_with(|| json!({}));
        n.entry("required").or_insert_with(|| json!([]));
    }
    n
}

struct RefRewriter<'a> {
    root: &'a Value,
    existing: Option<&'a Map<String, Value>>,
    names: HashMap<String, Option<String>>,
    defs: Map<String, Value>,
}

impl RefRewriter<'_> {
    fn rewrite(&mut self, v: &Value) -> Value {
        match v {
            Value::Array(a) => Value::Array(a.iter().map(|x| self.rewrite(x)).collect()),
            Value::Object(m) => {
                let mut m = m.clone();
                if let Some(r) = m.get("$ref").and_then(Value::as_str).map(str::to_string) {
                    if let Some(name) = self.def_name(&r) {
                        m.insert("$ref".into(), json!(format!("#/$defs/{name}")));
                    }
                }
                Value::Object(m.iter().map(|(k, x)| (k.clone(), self.rewrite(x))).collect())
            }
            other => other.clone(),
        }
    }

    fn def_name(&mut self, r: &str) -> Option<String> {
        if r.starts_with("#/$defs/") || !r.starts_with('#') {
            return None;
        }
        let pointer = urlencoding::decode(&r[1..]).ok()?.into_owned();
        if !(pointer.is_empty() || pointer.starts_with('/')) {
            return None;
        }
        if let Some(known) = self.names.get(r) {
            return known.clone();
        }
        let Some(target) = self.root.pointer(&pointer).cloned() else {
            self.names.insert(r.to_string(), None);
            return None;
        };
        let digest = ring::digest::digest(&ring::digest::SHA256, r.as_bytes());
        let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let mut name = format!("ref_{}", &hex[..12]);
        while self.existing.is_some_and(|e| e.contains_key(&name)) {
            name.push('_');
        }
        // Reserve the name first so recursive refs terminate.
        self.names.insert(r.to_string(), Some(name.clone()));
        self.defs.insert(name.clone(), json!({}));
        let rewritten = self.rewrite(&target);
        self.defs.insert(name.clone(), rewritten);
        Some(name)
    }
}

/// Hoist local JSON-Pointer `$ref`s into `$defs`, then normalize nullable
/// unions so every provider accepts the schema.
pub fn normalize_schema(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else { return json!({ "type": "object", "properties": {} }) };
    let mut rw = RefRewriter { root: schema, existing: obj.get("$defs").and_then(Value::as_object), names: HashMap::new(), defs: Map::new() };
    let mut result = rw.rewrite(schema);
    if !rw.defs.is_empty() {
        let mut defs = obj.get("$defs").and_then(Value::as_object).cloned().unwrap_or_default();
        for (k, v) in std::mem::take(&mut rw.defs) {
            defs.insert(k, v);
        }
        result["$defs"] = Value::Object(defs);
    }
    match result {
        Value::Object(m) => Value::Object(normalize_nullable(&m)),
        _ => json!({ "type": "object", "properties": {} }),
    }
}

// ---------------------------------------------------------------------------
// Server config

#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    Stdio,
    Sse,
    StreamableHttp,
}

impl Transport {
    pub fn as_str(&self) -> &'static str {
        match self {
            Transport::Stdio => "stdio",
            Transport::Sse => "sse",
            Transport::StreamableHttp => "streamableHttp",
        }
    }
}

/// The transport a server config asks for (explicit `type`, else command →
/// stdio, URL ending in `/sse` → SSE, other URLs → Streamable HTTP).
pub fn transport_of(srv: &Value) -> Transport {
    match srv.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "stdio" => return Transport::Stdio,
        "sse" => return Transport::Sse,
        "streamablehttp" | "http" => return Transport::StreamableHttp,
        _ => {}
    }
    if srv.get("command").and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty()) {
        return Transport::Stdio;
    }
    let url = srv.get("url").and_then(Value::as_str).unwrap_or("");
    let path = reqwest::Url::parse(url).map(|u| u.path().to_string()).unwrap_or_else(|_| url.to_string());
    if path.trim_end_matches('/').ends_with("/sse") {
        Transport::Sse
    } else {
        Transport::StreamableHttp
    }
}

pub fn is_disabled(srv: &Value) -> bool {
    srv.get("disabled").and_then(Value::as_bool) == Some(true) || srv.get("enabled").and_then(Value::as_bool) == Some(false)
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

fn str_map(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())
        .unwrap_or_default()
}

pub fn tool_timeout(srv: &Value) -> u64 {
    srv.get("toolTimeout")
        .or_else(|| srv.get("tool_timeout"))
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.ceil() as u64)))
        .filter(|t| *t > 0)
        .unwrap_or(DEFAULT_TOOL_TIMEOUT)
}

/// `enabledTools` (default `["*"]`).
pub fn enabled_tools(srv: &Value) -> Vec<String> {
    match srv.get("enabledTools").or_else(|| srv.get("enabled_tools")) {
        Some(v) if v.is_array() => str_list(Some(v)),
        _ => vec!["*".to_string()],
    }
}

fn uses_oauth(srv: &Value) -> bool {
    srv.get("auth").and_then(Value::as_str) == Some("oauth")
}

/// Replace `${VAR}` in every string of a user-configured server.
fn expand_server_env(v: &Value) -> Value {
    match v {
        Value::String(s) => json!(crate::config::expand_env(s)),
        Value::Array(a) => Value::Array(a.iter().map(expand_server_env).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), expand_server_env(x))).collect()),
        other => other.clone(),
    }
}

/// Environment for stdio servers: a small inherited set (like the MCP SDK's
/// default environment) plus the server's own `env`.
fn child_env(extra: &[(String, String)]) -> Vec<(String, String)> {
    #[cfg(windows)]
    const INHERIT: &[&str] = &[
        "APPDATA", "HOMEDRIVE", "HOMEPATH", "LOCALAPPDATA", "PATH", "PATHEXT", "PROCESSOR_ARCHITECTURE", "SYSTEMDRIVE",
        "SYSTEMROOT", "TEMP", "TMP", "USERNAME", "USERPROFILE", "COMSPEC", "WINDIR", "PROGRAMFILES", "PROGRAMFILES(X86)",
        "PROGRAMW6432", "PROGRAMDATA", "COMMONPROGRAMFILES", "ALLUSERSPROFILE", "PUBLIC", "NUMBER_OF_PROCESSORS", "OS",
        "USERDOMAIN", "COMPUTERNAME",
    ];
    #[cfg(not(windows))]
    const INHERIT: &[&str] = &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER", "LANG", "TMPDIR"];
    let mut env: Vec<(String, String)> = std::env::vars().filter(|(k, _)| INHERIT.contains(&k.to_ascii_uppercase().as_str())).collect();
    for (k, v) in extra {
        env.retain(|(ek, _)| !ek.eq_ignore_ascii_case(k));
        env.push((k.clone(), v.clone()));
    }
    env
}

fn env_get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

fn basename_lower(cmd: &str) -> String {
    cmd.replace('\\', "/").rsplit('/').next().unwrap_or("").to_ascii_lowercase()
}

/// `shutil.which` for Windows: PATH × PATHEXT.
fn which(cmd: &str, env: &[(String, String)]) -> Option<PathBuf> {
    let exts: Vec<String> = env_get(env, "PATHEXT")
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| e.to_ascii_lowercase())
        .collect();
    let has_ext = exts.iter().any(|e| cmd.to_ascii_lowercase().ends_with(e.as_str()));
    let try_base = |base: PathBuf| -> Option<PathBuf> {
        if has_ext && base.is_file() {
            return Some(base);
        }
        exts.iter().map(|e| PathBuf::from(format!("{}{e}", base.display()))).find(|p| p.is_file())
    };
    if cmd.contains('/') || cmd.contains('\\') {
        return try_base(PathBuf::from(cmd));
    }
    let path = env_get(env, "PATH").map(str::to_string).or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    std::env::split_paths(&path).find_map(|dir| try_base(dir.join(cmd)))
}

/// On Windows, `.cmd`/`.bat` launchers (npx, npm, …) must run through cmd.exe.
fn normalize_windows_command(command: &str, args: Vec<String>, env: &[(String, String)]) -> (String, Vec<String>) {
    if !cfg!(windows) {
        return (command.to_string(), args);
    }
    let base = basename_lower(command);
    if ["cmd", "cmd.exe", "powershell", "powershell.exe", "pwsh", "pwsh.exe"].contains(&base.as_str()) || base.ends_with(".exe") || base.ends_with(".com") {
        return (command.to_string(), args);
    }
    let resolved = which(command, env).map(|p| basename_lower(&p.to_string_lossy())).unwrap_or_default();
    let wrap = WINDOWS_SHELL_LAUNCHERS.contains(&base.as_str())
        || base.ends_with(".cmd")
        || base.ends_with(".bat")
        || resolved.ends_with(".cmd")
        || resolved.ends_with(".bat");
    if !wrap {
        return (command.to_string(), args);
    }
    let comspec = env_get(env, "COMSPEC").map(str::to_string).or_else(|| std::env::var("COMSPEC").ok()).unwrap_or_else(|| "cmd.exe".into());
    let mut full = vec!["/d".to_string(), "/c".to_string(), command.to_string()];
    full.extend(args);
    (comspec, full)
}

fn legacy_static_token(name: &str) -> Option<String> {
    let text = std::fs::read_to_string(data_dir().join("mcp_oauth.json")).ok()?;
    let map: HashMap<String, String> = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    map.get(name).cloned().filter(|t| !t.trim().is_empty())
}

// ---------------------------------------------------------------------------
// Capabilities as tools

#[derive(Debug, Clone, PartialEq)]
pub enum CapKind {
    Tool(String),
    Resource(String),
    Prompt(String),
}

#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub prefixed_name: String,
    pub server_name: String,
    pub kind: CapKind,
    pub description: String,
    pub parameters: Value,
    /// The server declared the tool read-only or idempotent, so a call may be
    /// replayed after a reconnect.
    pub replay_safe: bool,
    /// It only reads: calls may run side by side, and need no approval.
    pub read_only: bool,
}

impl McpToolSpec {
    /// The name the server knows (tool or prompt name, or resource URI).
    pub fn original_name(&self) -> &str {
        match &self.kind {
            CapKind::Tool(n) | CapKind::Resource(n) | CapKind::Prompt(n) => n,
        }
    }
}

fn tool_specs(server: &str, tools: &[Value], enabled: &[String]) -> Vec<McpToolSpec> {
    let allow_all = enabled.iter().any(|t| t == "*");
    let mut out: Vec<McpToolSpec> = Vec::new();
    for t in tools {
        let Some(raw) = t.get("name").and_then(Value::as_str) else { continue };
        let wrapped = tool_name(&format!("mcp_{server}_{raw}"));
        if !allow_all && !enabled.iter().any(|e| e == raw || *e == wrapped) {
            continue;
        }
        let ann = t.get("annotations");
        let flag = |k: &str| ann.and_then(|a| a.get(k)).and_then(Value::as_bool) == Some(true);
        let description = crate::tools::untrusted::defuse(t.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()).unwrap_or(raw)).into_owned();
        let schema = t.get("inputSchema").cloned().unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.retain(|s| s.prefixed_name != wrapped);
        out.push(McpToolSpec {
            prefixed_name: wrapped,
            server_name: server.to_string(),
            kind: CapKind::Tool(raw.to_string()),
            description,
            parameters: normalize_schema(&schema),
            replay_safe: flag("readOnlyHint") || flag("idempotentHint"),
            read_only: flag("readOnlyHint"),
        });
    }
    out
}

fn resource_specs(server: &str, resources: &[Value]) -> Vec<McpToolSpec> {
    resources
        .iter()
        .filter_map(|r| {
            let uri = r.get("uri").and_then(Value::as_str)?;
            let name = r.get("name").and_then(Value::as_str).unwrap_or(uri);
            let desc = r.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()).unwrap_or(name);
            Some(McpToolSpec {
                prefixed_name: tool_name(&format!("mcp_{server}_resource_{name}")),
                server_name: server.to_string(),
                kind: CapKind::Resource(uri.to_string()),
                description: format!("[MCP Resource] {desc}\nURI: {uri}"),
                parameters: json!({ "type": "object", "properties": {}, "required": [] }),
                replay_safe: true,
                read_only: true,
            })
        })
        .collect()
}

fn prompt_specs(server: &str, prompts: &[Value]) -> Vec<McpToolSpec> {
    prompts
        .iter()
        .filter_map(|p| {
            let name = p.get("name").and_then(Value::as_str)?;
            let desc = p.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()).unwrap_or(name);
            let mut props = Map::new();
            let mut required = Vec::new();
            for a in p.get("arguments").and_then(Value::as_array).into_iter().flatten() {
                let Some(an) = a.get("name").and_then(Value::as_str) else { continue };
                let mut prop = json!({ "type": "string" });
                if let Some(d) = a.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                    prop["description"] = json!(d);
                }
                props.insert(an.to_string(), prop);
                if a.get("required").and_then(Value::as_bool) == Some(true) {
                    required.push(json!(an));
                }
            }
            Some(McpToolSpec {
                prefixed_name: tool_name(&format!("mcp_{server}_prompt_{name}")),
                server_name: server.to_string(),
                kind: CapKind::Prompt(name.to_string()),
                description: format!("[MCP Prompt] {desc}\nReturns a filled prompt template that can be used as a workflow guide."),
                parameters: json!({ "type": "object", "properties": props, "required": required }),
                replay_safe: true,
                read_only: true,
            })
        })
        .collect()
}

async fn list_all(client: &Client, method: &str, key: &str) -> Result<Vec<Value>, RpcError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen = HashSet::new();
    loop {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let page = client.request(method, params, LIST_TIMEOUT).await?;
        out.extend(page.get(key).and_then(Value::as_array).cloned().unwrap_or_default());
        match page.get("nextCursor").and_then(Value::as_str).filter(|c| !c.is_empty()) {
            Some(c) => {
                if !seen.insert(c.to_string()) {
                    return Err(RpcError::new(ErrKind::Rpc(0), format!("{method} returned a repeated pagination cursor")));
                }
                cursor = Some(c.to_string());
            }
            None => return Ok(out),
        }
    }
}

/// Everything the server offers, filtered by `enabledTools`. Resources and
/// prompts are only added when every tool is enabled (`["*"]`).
async fn discover_caps(client: &Client, server: &str, caps: &Value, srv: &Value) -> Result<Vec<McpToolSpec>, RpcError> {
    let declared = caps.as_object().is_some_and(|c| c.contains_key("tools") || c.contains_key("resources") || c.contains_key("prompts"));
    let mut specs = Vec::new();
    if caps.get("tools").is_some() || !declared {
        let tools = list_all(client, "tools/list", "tools").await?;
        let enabled = enabled_tools(srv);
        specs = tool_specs(server, &tools, &enabled);
        if !enabled.iter().any(|e| e == "*") {
            let raw: HashSet<&str> = tools.iter().filter_map(|t| t.get("name").and_then(Value::as_str)).collect();
            let wrapped: HashSet<String> = raw.iter().map(|r| tool_name(&format!("mcp_{server}_{r}"))).collect();
            let missing: Vec<&String> = enabled.iter().filter(|e| !raw.contains(e.as_str()) && !wrapped.contains(*e)).collect();
            if !missing.is_empty() {
                eprintln!("MCP server '{server}': enabledTools entries not found: {missing:?}");
            }
        }
    }
    if enabled_tools(srv).iter().any(|e| e == "*") {
        if caps.get("resources").is_some() {
            if let Ok(res) = list_all(client, "resources/list", "resources").await {
                specs.extend(resource_specs(server, &res));
            }
        }
        if caps.get("prompts").is_some() {
            if let Ok(prompts) = list_all(client, "prompts/list", "prompts").await {
                specs.extend(prompt_specs(server, &prompts));
            }
        }
    }
    // Later registrations replace earlier ones with the same name.
    let mut seen = HashSet::new();
    let mut deduped: Vec<McpToolSpec> = specs.into_iter().rev().filter(|s| seen.insert(s.prefixed_name.clone())).collect();
    deduped.reverse();
    Ok(deduped)
}

// ---------------------------------------------------------------------------
// Results

/// A rendered MCP result: text for the model plus images it should see.
#[derive(Debug, Clone, Default)]
pub struct McpOutput {
    pub text: String,
    pub images: Vec<String>,
}

fn block_image_url(block: &Value) -> Option<String> {
    match block.get("type").and_then(Value::as_str)? {
        "image" => {
            let data = block.get("data").and_then(Value::as_str)?;
            let mime = block.get("mimeType").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("image/png");
            Some(format!("data:{mime};base64,{data}"))
        }
        "resource" => {
            let r = block.get("resource")?;
            let blob = r.get("blob").and_then(Value::as_str)?;
            let mime = r.get("mimeType").and_then(Value::as_str).filter(|m| m.starts_with("image/"))?;
            Some(format!("data:{mime};base64,{blob}"))
        }
        _ => None,
    }
}

fn render_tool_result(res: &Value, media_dir: &Path, server: &str) -> (McpOutput, bool) {
    let mut texts = Vec::new();
    let mut artifacts = Vec::new();
    let mut images = Vec::new();
    for block in res.get("content").and_then(Value::as_array).into_iter().flatten() {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            texts.push(block.get("text").and_then(Value::as_str).unwrap_or("").to_string());
            continue;
        }
        if let Some(url) = block_image_url(block) {
            let _ = std::fs::create_dir_all(media_dir);
            match crate::media_ai::save_data_url(media_dir, &url) {
                Ok(path) => {
                    artifacts.push(json!({ "path": path.to_string_lossy(), "provider": format!("mcp:{server}") }));
                    images.push(url);
                }
                Err(_) => texts.push("(MCP tool returned an image that could not be stored)".into()),
            }
            continue;
        }
        match block.get("type").and_then(Value::as_str) {
            Some("resource") if block["resource"].get("text").is_some() => {
                texts.push(block["resource"]["text"].as_str().unwrap_or("").to_string());
            }
            Some("audio") => {
                let mime = block.get("mimeType").and_then(Value::as_str).unwrap_or("audio");
                let n = block.get("data").and_then(Value::as_str).map(str::len).unwrap_or(0);
                texts.push(format!("[Audio content: {mime}, {n} base64 chars]"));
            }
            _ => texts.push(block.to_string()),
        }
    }
    if texts.is_empty() && artifacts.is_empty() {
        if let Some(s) = res.get("structuredContent").filter(|v| !v.is_null()) {
            texts.push(s.to_string());
        }
    }
    let is_error = res.get("isError").and_then(Value::as_bool) == Some(true);
    let text = if !artifacts.is_empty() {
        let mut payload = json!({
            "artifacts": artifacts,
            "next_step": "These images were returned by an MCP tool and saved as local artifacts. Call the message tool with the artifact 'path' values in the media parameter to deliver the images to the user. Do not paste base64 or raw paths into your reply unless the user asks for debug details.",
        });
        let joined: Vec<&str> = texts.iter().map(String::as_str).filter(|t| !t.is_empty()).collect();
        if !joined.is_empty() {
            payload["text"] = json!(joined.join("\n"));
        }
        payload.to_string()
    } else {
        let t = texts.join("\n");
        if t.is_empty() { "(no output)".to_string() } else { t }
    };
    (McpOutput { text, images }, is_error)
}

fn render_resource(res: &Value) -> String {
    let mut parts = Vec::new();
    for c in res.get("contents").and_then(Value::as_array).into_iter().flatten() {
        if let Some(t) = c.get("text").and_then(Value::as_str) {
            parts.push(t.to_string());
        } else if let Some(b) = c.get("blob").and_then(Value::as_str) {
            parts.push(format!("[Binary resource: {} bytes]", b.len()));
        } else {
            parts.push(c.to_string());
        }
    }
    let t = parts.join("\n");
    if t.is_empty() { "(no output)".into() } else { t }
}

fn render_prompt(res: &Value) -> String {
    let mut parts = Vec::new();
    for m in res.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let content = m.get("content").cloned().unwrap_or(Value::Null);
        let blocks = match content {
            Value::Array(a) => a,
            other => vec![other],
        };
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => parts.push(b.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                _ => parts.push(b.to_string()),
            }
        }
    }
    let t = parts.join("\n");
    if t.is_empty() { "(no output)".into() } else { t }
}

fn unknown_outcome(reason: &str) -> String {
    format!(
        "(MCP tool call outcome is unknown; {reason}. The operation may have completed and was not replayed after this failure. Check its outcome before retrying to avoid duplicate side effects.)"
    )
}

// ---------------------------------------------------------------------------
// Manager

#[derive(Debug, Clone, PartialEq)]
pub enum ServerStatus {
    Connecting,
    Connected,
    Failed,
    AuthorizationRequired,
}

impl ServerStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ServerStatus::Connecting => "connecting",
            ServerStatus::Connected => "connected",
            ServerStatus::Failed => "failed",
            ServerStatus::AuthorizationRequired => "authorization_required",
        }
    }
}

struct ServerSlot {
    /// `None` for `tools.mcpServers`, else the plugin's name.
    plugin: Option<String>,
    cfg: Value,
    sig: String,
    status: ServerStatus,
    error: Option<String>,
    client: Option<Arc<Client>>,
    caps: Value,
    tools: Vec<McpToolSpec>,
    server_info: String,
    generation: u64,
    failures: u32,
    retry_at: Option<Instant>,
}

/// What the settings page shows for one server.
#[derive(Debug, Clone)]
pub struct ServerView {
    pub name: String,
    pub plugin: Option<String>,
    pub transport: String,
    pub status: ServerStatus,
    pub error: Option<String>,
    pub server_info: String,
    /// (name, description) of every capability exposed as a tool.
    pub tools: Vec<(String, String)>,
    pub signed_in: bool,
    pub can_sign_in: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SignIn {
    Pending,
    Done,
    Failed(String),
}

#[derive(Default)]
struct Env {
    proxy: Option<String>,
    media_dir: PathBuf,
}

#[derive(Default)]
pub struct McpRuntimeManager {
    servers: RwLock<HashMap<String, ServerSlot>>,
    http: std::sync::RwLock<Option<reqwest::Client>>,
    env: std::sync::RwLock<Env>,
    locks: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    sign_ins: std::sync::Mutex<HashMap<String, (SignIn, Arc<tokio::sync::Notify>)>>,
}

/// User servers plus servers of enabled plugins (user config wins on a
/// name clash), minus disabled ones.
pub fn effective_servers(cfg: &Config) -> BTreeMap<String, (Option<String>, Value)> {
    let ws = PathBuf::from(&cfg.agents.defaults.workspace);
    let mut out: BTreeMap<String, (Option<String>, Value)> =
        crate::plugins::mcp_servers(&ws).into_iter().map(|(name, (plugin, srv))| (name, (Some(plugin), srv))).collect();
    for (name, srv) in &cfg.tools.mcp_servers {
        out.insert(name.clone(), (None, expand_server_env(srv)));
    }
    out.retain(|_, (_, srv)| !is_disabled(srv));
    out
}

fn backoff(failures: u32) -> Duration {
    Duration::from_secs((15u64 << failures.saturating_sub(1).min(6)).min(600))
}

impl McpRuntimeManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn http(&self) -> reqwest::Client {
        self.http.read().unwrap().clone().unwrap_or_default()
    }

    fn lock_for(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(name.to_string()).or_default().clone()
    }

    /// Bring the running servers in line with the config: drop removed ones,
    /// (re)connect new, changed and failed ones in parallel.
    pub async fn sync_from_config(self: &Arc<Self>, http: &reqwest::Client, cfg: &Config) {
        *self.http.write().unwrap() = Some(http.clone());
        {
            let mut env = self.env.write().unwrap();
            env.proxy = crate::config::network_proxy(cfg);
            env.media_dir = PathBuf::from(&cfg.tools.image_generation.save_dir);
        }
        let wanted = effective_servers(cfg);
        let mut to_connect = Vec::new();
        {
            let mut guard = self.servers.write().await;
            guard.retain(|k, _| wanted.contains_key(k));
            for (name, (plugin, srv)) in &wanted {
                let sig = srv.to_string();
                if let Some(s) = guard.get_mut(name) {
                    if s.sig == sig && s.status != ServerStatus::Failed {
                        s.plugin = plugin.clone();
                        continue;
                    }
                }
                guard.insert(
                    name.clone(),
                    ServerSlot {
                        plugin: plugin.clone(),
                        cfg: srv.clone(),
                        sig,
                        status: ServerStatus::Connecting,
                        error: None,
                        client: None,
                        caps: Value::Null,
                        tools: Vec::new(),
                        server_info: String::new(),
                        generation: 0,
                        failures: 0,
                        retry_at: None,
                    },
                );
                to_connect.push(name.clone());
            }
        }
        let jobs = to_connect.into_iter().map(|name| {
            let me = self.clone();
            async move { me.connect(&name).await }
        });
        futures_util::future::join_all(jobs).await;
    }

    /// Reconnect one server now (settings page button).
    pub async fn reconnect(self: &Arc<Self>, name: &str) {
        if let Some(s) = self.servers.write().await.get_mut(name) {
            s.failures = 0;
        }
        self.connect(name).await;
    }

    /// Retry failed servers whose backoff has passed. Called periodically.
    pub async fn maintain(self: &Arc<Self>) {
        let now = Instant::now();
        let due: Vec<String> = self
            .servers
            .read()
            .await
            .iter()
            .filter(|(_, s)| s.status == ServerStatus::Failed && s.retry_at.is_some_and(|t| t <= now))
            .map(|(k, _)| k.clone())
            .collect();
        for name in due {
            self.connect(&name).await;
        }
    }

    async fn connect(self: &Arc<Self>, name: &str) {
        let held = self.lock_for(name).lock_owned().await;
        self.connect_held(name, held).await;
    }

    /// Connects in a task of its own. Who waits for it may go away (the user
    /// presses Stop during a call that had to connect again), and a server left
    /// half-way would stay "connecting" for good.
    async fn connect_held(self: &Arc<Self>, name: &str, held: tokio::sync::OwnedMutexGuard<()>) {
        let (me, name) = (self.clone(), name.to_string());
        let task = tokio::spawn(async move {
            let _held = held;
            me.connect_locked(&name).await;
        });
        let _ = task.await;
    }

    async fn connect_locked(self: &Arc<Self>, name: &str) {
        let (srv, generation) = {
            let mut guard = self.servers.write().await;
            let Some(s) = guard.get_mut(name) else { return };
            s.generation += 1;
            s.status = ServerStatus::Connecting;
            s.client = None;
            (s.cfg.clone(), s.generation)
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let result = self.open(name, &srv, tx).await;
        let mut guard = self.servers.write().await;
        let Some(s) = guard.get_mut(name) else { return };
        if s.generation != generation {
            return;
        }
        match result {
            Ok((client, caps, tools, info)) => {
                s.status = ServerStatus::Connected;
                s.error = None;
                s.client = Some(client);
                s.caps = caps;
                s.tools = tools;
                s.server_info = info;
                s.failures = 0;
                s.retry_at = None;
                self.watch(name.to_string(), generation, rx);
            }
            Err((status, msg)) => {
                s.status = status.clone();
                s.error = Some(msg);
                s.tools.clear();
                if status == ServerStatus::Failed {
                    s.failures += 1;
                    s.retry_at = Some(Instant::now() + backoff(s.failures));
                } else {
                    s.retry_at = None;
                }
            }
        }
    }

    async fn open(
        &self,
        name: &str,
        srv: &Value,
        events: mpsc::UnboundedSender<Notification>,
    ) -> Result<(Arc<Client>, Value, Vec<McpToolSpec>, String), (ServerStatus, String)> {
        let failed = |m: String| (ServerStatus::Failed, m);
        let transport = transport_of(srv);
        let client = match transport {
            Transport::Stdio => {
                if srv.get("useProxy").and_then(Value::as_bool) == Some(true) {
                    return Err(failed("useProxy is only supported for SSE and Streamable HTTP servers".into()));
                }
                let command = srv.get("command").and_then(Value::as_str).unwrap_or("").trim();
                if command.is_empty() {
                    return Err(failed("Missing command for stdio MCP server".into()));
                }
                let env = child_env(&str_map(srv.get("env")));
                let (program, args) = normalize_windows_command(command, str_list(srv.get("args")), &env);
                let cwd = srv.get("cwd").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()).map(PathBuf::from);
                if let Some(c) = &cwd {
                    if !c.is_dir() {
                        return Err(failed(format!("cwd does not exist: {}", c.display())));
                    }
                }
                Client::spawn_stdio(StdioOptions { program, args, env, cwd }, events).map_err(failed)?
            }
            Transport::Sse | Transport::StreamableHttp => {
                let url = srv.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
                if url.is_empty() {
                    return Err(failed("Missing URL for remote MCP server".into()));
                }
                let mut headers = str_map(srv.get("headers"));
                let has_auth = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
                if !has_auth && uses_oauth(srv) && !crate::mcp_oauth::has_credentials(name, &url) {
                    if let Some(tok) = legacy_static_token(name) {
                        headers.push(("Authorization".into(), format!("Bearer {tok}")));
                    } else {
                        return Err((ServerStatus::AuthorizationRequired, "Sign in to connect this server.".into()));
                    }
                }
                let proxy = if srv.get("useProxy").and_then(Value::as_bool) == Some(true) { self.env.read().unwrap().proxy.clone() } else { None };
                let client = crate::providers::client_for(&self.http(), proxy.as_deref()).map_err(|e| failed(e.message))?;
                let opts = HttpOptions { url, headers, client, oauth: (!has_auth).then(|| name.to_string()) };
                if transport == Transport::Sse {
                    Client::connect_sse(opts, events).await.map_err(|e| classify(&e))?
                } else {
                    Client::http(opts, events)
                }
            }
        };
        let timeout = if transport == Transport::Stdio { CONNECT_TIMEOUT_STDIO } else { CONNECT_TIMEOUT_HTTP };
        let init = match client.initialize(timeout).await {
            Ok(v) => v,
            Err(e) => {
                let (status, mut msg) = classify(&e);
                let tail = client.stderr_tail();
                if !tail.trim().is_empty() && !msg.contains(tail.trim()) {
                    msg = format!("{msg}\n{}", crate::mcp_transport::first_chars(tail.trim(), 800));
                }
                return Err((status, msg));
            }
        };
        let caps = init.get("capabilities").cloned().unwrap_or(Value::Null);
        let info = init
            .get("serverInfo")
            .map(|i| format!("{} {}", i.get("name").and_then(Value::as_str).unwrap_or(""), i.get("version").and_then(Value::as_str).unwrap_or("")).trim().to_string())
            .unwrap_or_default();
        let tools = discover_caps(&client, name, &caps, srv).await.map_err(|e| classify(&e))?;
        Ok((Arc::new(client), caps, tools, info))
    }

    /// Follow a connection's notifications: refresh lists on `list_changed`,
    /// schedule a reconnect when it closes.
    fn watch(self: &Arc<Self>, name: String, generation: u64, mut rx: mpsc::UnboundedReceiver<Notification>) {
        let weak: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some((method, params)) = rx.recv().await {
                let Some(me) = weak.upgrade() else { break };
                match method.as_str() {
                    "notifications/tools/list_changed" | "notifications/resources/list_changed" | "notifications/prompts/list_changed" => {
                        me.relist(&name, generation).await;
                    }
                    "$/closed" => {
                        let reason = params.get("reason").and_then(Value::as_str).unwrap_or("connection closed").to_string();
                        let mut guard = me.servers.write().await;
                        if let Some(s) = guard.get_mut(&name) {
                            if s.generation == generation && s.status == ServerStatus::Connected {
                                s.status = ServerStatus::Failed;
                                s.error = Some(reason);
                                s.client = None;
                                s.failures += 1;
                                // First drop: retry soon; repeated drops back off.
                                s.retry_at = Some(Instant::now() + if s.failures == 1 { Duration::from_secs(2) } else { backoff(s.failures) });
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });
    }

    async fn relist(&self, name: &str, generation: u64) {
        let (client, caps, srv) = {
            let guard = self.servers.read().await;
            let Some(s) = guard.get(name).filter(|s| s.generation == generation) else { return };
            let Some(c) = s.client.clone() else { return };
            (c, s.caps.clone(), s.cfg.clone())
        };
        if let Ok(tools) = discover_caps(&client, name, &caps, &srv).await {
            if let Some(s) = self.servers.write().await.get_mut(name).filter(|s| s.generation == generation) {
                s.tools = tools;
            }
        }
    }

    /// Whether the server says that this tool (by its `mcp_…` name) only reads.
    /// `false` while the servers are being changed.
    pub fn is_read_only(&self, prefixed: &str) -> bool {
        self.servers.try_read().is_ok_and(|g| g.values().any(|s| s.tools.iter().any(|t| t.read_only && t.prefixed_name == prefixed)))
    }

    pub async fn openai_tool_definitions(&self) -> Vec<Value> {
        let guard = self.servers.read().await;
        let mut names: Vec<&String> = guard.keys().collect();
        names.sort();
        let mut defs = Vec::new();
        for n in names {
            let s = &guard[n];
            if s.status != ServerStatus::Connected {
                continue;
            }
            for t in &s.tools {
                defs.push(json!({
                    "type": "function",
                    "function": { "name": t.prefixed_name, "description": t.description, "parameters": t.parameters }
                }));
            }
        }
        defs
    }

    /// A usable client for `name`, reconnecting when the current one is
    /// closed or is the `stale` one a failed call just used.
    async fn ensure_client(self: &Arc<Self>, name: &str, stale: Option<&Arc<Client>>) -> Result<Arc<Client>, String> {
        let held = self.lock_for(name).lock_owned().await;
        {
            let guard = self.servers.read().await;
            let s = guard.get(name).ok_or_else(|| format!("MCP server '{name}' is not configured"))?;
            if let Some(c) = &s.client {
                if !c.is_closed() && stale.is_none_or(|old| !Arc::ptr_eq(old, c)) {
                    return Ok(c.clone());
                }
            }
            if s.status == ServerStatus::AuthorizationRequired {
                return Err(format!("MCP server '{name}' needs you to sign in (Settings → MCP)"));
            }
        }
        self.connect_held(name, held).await;
        let guard = self.servers.read().await;
        let s = guard.get(name).ok_or_else(|| format!("MCP server '{name}' is not configured"))?;
        match &s.client {
            Some(c) if s.status == ServerStatus::Connected => Ok(c.clone()),
            _ => Err(s.error.clone().unwrap_or_else(|| "not connected".into())),
        }
    }

    async fn mark_auth_required(&self, name: &str, msg: &str) {
        if let Some(s) = self.servers.write().await.get_mut(name) {
            s.status = ServerStatus::AuthorizationRequired;
            s.error = Some(msg.to_string());
            s.client = None;
        }
    }

    /// Run an MCP tool, resource read or prompt by its prefixed name.
    /// `None` when no connected server offers that name.
    pub async fn call_prefixed_tool(self: &Arc<Self>, prefixed_name: &str, args: Value) -> Option<Result<McpOutput, String>> {
        let (server, spec, timeout) = {
            let guard = self.servers.read().await;
            guard.iter().find_map(|(n, s)| {
                let spec = s.tools.iter().find(|t| t.prefixed_name == prefixed_name)?;
                Some((n.clone(), spec.clone(), tool_timeout(&s.cfg)))
            })?
        };
        Some(self.invoke(&server, &spec, args, Duration::from_secs(timeout)).await)
    }

    async fn invoke(self: &Arc<Self>, server: &str, spec: &McpToolSpec, args: Value, timeout: Duration) -> Result<McpOutput, String> {
        let op = match spec.kind {
            CapKind::Tool(_) => "tool call",
            CapKind::Resource(_) => "resource read",
            CapKind::Prompt(_) => "prompt call",
        };
        let secs = timeout.as_secs();
        let mut stale: Option<Arc<Client>> = None;
        let mut reconnected = false;
        loop {
            let client = self.ensure_client(server, stale.as_ref()).await.map_err(|e| format!("(MCP {op} failed: {e})"))?;
            if !spec.replay_safe {
                // A failed ping proves the call was never sent, so a stale
                // session can be repaired before a non-replayable call.
                match client.request("ping", json!({}), PING_TIMEOUT.min(timeout)).await {
                    Ok(_) => {}
                    Err(e) if matches!(e.kind, ErrKind::Rpc(_)) => {}
                    Err(e) if e.kind == ErrKind::AuthRequired => {
                        self.mark_auth_required(server, &e.message).await;
                        return Err(format!("(MCP server '{server}' needs you to sign in again: Settings → MCP)"));
                    }
                    Err(e) if !reconnected => {
                        let _ = e;
                        reconnected = true;
                        stale = Some(client);
                        continue;
                    }
                    Err(e) => return Err(format!("(MCP {op} failed: {e})")),
                }
            }
            let (method, params) = match &spec.kind {
                CapKind::Tool(n) => ("tools/call", json!({ "name": n, "arguments": args })),
                CapKind::Resource(uri) => ("resources/read", json!({ "uri": uri })),
                CapKind::Prompt(n) => ("prompts/get", json!({ "name": n, "arguments": args })),
            };
            match client.request(method, params, timeout).await {
                Ok(res) => {
                    return match &spec.kind {
                        CapKind::Tool(_) => {
                            let media = self.env.read().unwrap().media_dir.clone();
                            let (out, is_error) = render_tool_result(&res, &media, server);
                            if is_error { Err(out.text) } else { Ok(out) }
                        }
                        CapKind::Resource(_) => Ok(McpOutput { text: render_resource(&res), images: Vec::new() }),
                        CapKind::Prompt(_) => Ok(McpOutput { text: render_prompt(&res), images: Vec::new() }),
                    };
                }
                Err(e) => match e.kind {
                    ErrKind::Timeout => {
                        return Err(if spec.replay_safe { format!("(MCP {op} timed out after {secs}s)") } else { unknown_outcome(&format!("timed out after {secs}s")) });
                    }
                    ErrKind::Transport { .. } | ErrKind::SessionExpired => {
                        let not_processed = matches!(e.kind, ErrKind::Transport { sent: false } | ErrKind::SessionExpired);
                        if !reconnected && (spec.replay_safe || not_processed) {
                            reconnected = true;
                            stale = Some(client);
                            continue;
                        }
                        if !spec.replay_safe && !not_processed {
                            return Err(unknown_outcome("lost its response (connection closed)"));
                        }
                        return Err(format!("(MCP {op} failed: {e})"));
                    }
                    ErrKind::AuthRequired => {
                        self.mark_auth_required(server, &e.message).await;
                        return Err(format!("(MCP server '{server}' needs you to sign in again: Settings → MCP)"));
                    }
                    ErrKind::Rpc(code) if matches!(spec.kind, CapKind::Prompt(_)) => {
                        return Err(format!("(MCP prompt call failed: {} [code {code}])", e.message));
                    }
                    _ => return Err(format!("(MCP {op} failed: {e})")),
                },
            }
        }
    }

    /// Every configured server with its live state.
    pub async fn snapshot(&self) -> Vec<ServerView> {
        let guard = self.servers.read().await;
        Self::views(&guard)
    }

    /// `snapshot` without waiting: `None` while the list is being changed
    /// (for the UI thread, which must never block).
    pub fn try_snapshot(&self) -> Option<Vec<ServerView>> {
        self.servers.try_read().ok().map(|g| Self::views(&g))
    }

    fn views(guard: &HashMap<String, ServerSlot>) -> Vec<ServerView> {
        let mut out: Vec<ServerView> = guard
            .iter()
            .map(|(name, s)| {
                let transport = transport_of(&s.cfg);
                let url = s.cfg.get("url").and_then(Value::as_str).unwrap_or("");
                let remote = transport != Transport::Stdio;
                ServerView {
                    name: name.clone(),
                    plugin: s.plugin.clone(),
                    transport: transport.as_str().to_string(),
                    status: s.status.clone(),
                    error: s.error.clone(),
                    server_info: s.server_info.clone(),
                    tools: s.tools.iter().map(|t| (t.prefixed_name.clone(), t.description.clone())).collect(),
                    signed_in: remote && crate::mcp_oauth::has_credentials(name, url),
                    can_sign_in: remote && (uses_oauth(&s.cfg) || s.status == ServerStatus::AuthorizationRequired || crate::mcp_oauth::has_credentials(name, url)),
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Browser sign-in for a remote server, then reconnect it. Starting a new
    /// sign-in for the same server cancels the previous one.
    pub async fn sign_in(self: &Arc<Self>, name: &str, open_url: impl FnOnce(&str) + Send) -> Result<(), String> {
        let srv = self.servers.read().await.get(name).map(|s| s.cfg.clone()).ok_or_else(|| format!("MCP server '{name}' is not configured"))?;
        let url = srv.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if url.is_empty() || transport_of(&srv) == Transport::Stdio {
            return Err("Only SSE and Streamable HTTP servers can sign in.".into());
        }
        let cancel = Arc::new(tokio::sync::Notify::new());
        let previous = self.sign_ins.lock().unwrap().insert(name.to_string(), (SignIn::Pending, cancel.clone()));
        if let Some((_, old)) = previous {
            old.notify_one();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let proxy = if srv.get("useProxy").and_then(Value::as_bool) == Some(true) { self.env.read().unwrap().proxy.clone() } else { None };
        let http = crate::providers::client_for(&self.http(), proxy.as_deref()).map_err(|e| e.message)?;
        let settings = crate::mcp_oauth::ClientSettings::from_server(&srv);
        let result = tokio::select! {
            r = crate::mcp_oauth::authorize(&http, name, &url, &settings, open_url) => r,
            _ = cancel.notified() => Err("cancelled".to_string()),
        };
        {
            let mut flows = self.sign_ins.lock().unwrap();
            if let Some(entry) = flows.get_mut(name).filter(|(_, c)| Arc::ptr_eq(c, &cancel)) {
                entry.0 = match &result {
                    Ok(()) => SignIn::Done,
                    Err(e) => SignIn::Failed(e.clone()),
                };
            }
        }
        if result.is_ok() {
            self.reconnect(name).await;
        }
        result
    }

    pub fn sign_in_state(&self, name: &str) -> Option<SignIn> {
        self.sign_ins.lock().unwrap().get(name).map(|(s, _)| s.clone())
    }

    pub async fn sign_out(self: &Arc<Self>, name: &str) {
        crate::mcp_oauth::logout(name);
        self.sign_ins.lock().unwrap().remove(name);
        self.reconnect(name).await;
    }
}

fn classify(e: &RpcError) -> (ServerStatus, String) {
    if e.kind == ErrKind::AuthRequired {
        (ServerStatus::AuthorizationRequired, "Sign in to connect this server.".into())
    } else {
        (ServerStatus::Failed, e.message.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_nanobot() {
        assert_eq!(tool_name("mcp_my server_get.item"), "mcp_my_server_get_item");
        assert_eq!(tool_name("mcp_a__b___c"), "mcp_a_b_c");
        assert_eq!(tool_name("mcp_Git-Hub_CreateIssue"), "mcp_Git-Hub_CreateIssue");
        let long = format!("mcp_srv_{}", "x".repeat(80));
        let limited = tool_name(&long);
        assert_eq!(limited.len(), 64);
        assert_eq!(&limited[..55], &long[..55]);
        assert_eq!(limited.as_bytes()[55], b'_');
    }

    #[test]
    fn schema_refs_are_hoisted_and_nullables_normalized() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": { "$ref": "#/definitions/Thing" },
                "b": { "type": ["string", "null"] },
                "c": { "anyOf": [{ "type": "integer" }, { "type": "null" }], "description": "n" },
                "d": { "$ref": "#/$defs/Kept" }
            },
            "definitions": { "Thing": { "type": "object", "properties": { "self": { "$ref": "#/definitions/Thing" } } } },
            "$defs": { "Kept": { "type": "string" } }
        });
        let n = normalize_schema(&schema);
        let r = n["properties"]["a"]["$ref"].as_str().unwrap();
        assert!(r.starts_with("#/$defs/ref_"));
        let name = r.trim_start_matches("#/$defs/");
        assert_eq!(n["$defs"][name]["properties"]["self"]["$ref"], json!(r));
        assert_eq!(n["$defs"][name]["required"], json!([]));
        assert_eq!(n["$defs"]["Kept"], json!({ "type": "string" }));
        assert_eq!(n["properties"]["b"], json!({ "type": "string", "nullable": true }));
        assert_eq!(n["properties"]["c"], json!({ "type": "integer", "description": "n", "nullable": true }));
        assert_eq!(n["properties"]["d"]["$ref"], "#/$defs/Kept");
        assert_eq!(n["required"], json!([]));
        assert_eq!(normalize_schema(&json!(null)), json!({ "type": "object", "properties": {} }));
    }

    #[test]
    fn enabled_tools_accept_raw_or_wrapped_names() {
        let tools = vec![json!({"name": "read", "inputSchema": {"type": "object"}}), json!({"name": "write"}), json!({"name": "del", "annotations": {"idempotentHint": true}})];
        let all = tool_specs("fs", &tools, &["*".into()]);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].description, "read");
        assert!(!all[0].replay_safe && all[2].replay_safe);
        let some = tool_specs("fs", &tools, &["read".into(), "mcp_fs_write".into()]);
        assert_eq!(some.iter().map(|s| s.prefixed_name.as_str()).collect::<Vec<_>>(), vec!["mcp_fs_read", "mcp_fs_write"]);
        assert!(tool_specs("fs", &tools, &[]).is_empty());
    }

    #[test]
    fn resources_and_prompts_become_tools() {
        let r = resource_specs("docs", &[json!({"uri": "file:///a.md", "name": "readme", "description": "The readme"})]);
        assert_eq!(r[0].prefixed_name, "mcp_docs_resource_readme");
        assert_eq!(r[0].description, "[MCP Resource] The readme\nURI: file:///a.md");
        let p = prompt_specs("docs", &[json!({"name": "review", "arguments": [{"name": "code", "required": true, "description": "src"}, {"name": "style"}]})]);
        assert_eq!(p[0].prefixed_name, "mcp_docs_prompt_review");
        assert_eq!(p[0].parameters["required"], json!(["code"]));
        assert_eq!(p[0].parameters["properties"]["code"]["description"], "src");
        assert!(p[0].description.starts_with("[MCP Prompt] review\n"));
    }

    #[test]
    fn transports_are_detected() {
        assert_eq!(transport_of(&json!({"command": "npx"})), Transport::Stdio);
        assert_eq!(transport_of(&json!({"url": "https://x.dev/sse"})), Transport::Sse);
        assert_eq!(transport_of(&json!({"url": "https://x.dev/sse/"})), Transport::Sse);
        assert_eq!(transport_of(&json!({"url": "https://x.dev/mcp"})), Transport::StreamableHttp);
        assert_eq!(transport_of(&json!({"type": "streamable-http", "url": "https://x.dev/sse"})), Transport::StreamableHttp);
    }

    #[test]
    fn tool_results_render_text_errors_and_resources() {
        let dir = std::env::temp_dir();
        let (out, err) = render_tool_result(&json!({"content": [{"type": "text", "text": "hi"}, {"type": "text", "text": "there"}]}), &dir, "s");
        assert_eq!(out.text, "hi\nthere");
        assert!(!err);
        let (out, err) = render_tool_result(&json!({"content": [], "isError": true}), &dir, "s");
        assert_eq!(out.text, "(no output)");
        assert!(err);
        assert_eq!(render_resource(&json!({"contents": [{"uri": "a", "text": "x"}, {"uri": "b", "blob": "AAAA"}]})), "x\n[Binary resource: 4 bytes]");
        assert_eq!(render_prompt(&json!({"messages": [{"role": "user", "content": {"type": "text", "text": "do it"}}]})), "do it");
    }

    #[test]
    fn preset_fields_round_trip() {
        let field = |kind: &str, key: &str, prefix: &str| McpPresetFieldDef {
            name: "f".into(),
            label: "F".into(),
            target: (kind.into(), key.into()),
            secret: true,
            required: true,
            env_var: None,
            placeholder: String::new(),
            value_prefix: prefix.into(),
        };
        let mut srv = json!({"url": "https://x.dev/mcp?a=1"});
        let h = field("header", "Authorization", "Bearer ");
        apply_field_to_server(&mut srv, &h, "tok");
        assert_eq!(srv["headers"]["Authorization"], "Bearer tok");
        assert_eq!(extract_field_value(&srv, &h).as_deref(), Some("tok"));
        let q = field("url_param", "key", "");
        apply_field_to_server(&mut srv, &q, "v 1");
        apply_field_to_server(&mut srv, &q, "v2");
        assert_eq!(extract_field_value(&srv, &q).as_deref(), Some("v2"));
        let a = field("arg", "--token", "");
        let mut s2 = json!({"command": "x", "args": ["run"]});
        apply_field_to_server(&mut s2, &a, "t1");
        apply_field_to_server(&mut s2, &a, "t2");
        assert_eq!(s2["args"], json!(["run", "--token", "t2"]));
    }

    #[test]
    fn imports_parse_both_shapes() {
        let a = parse_import(r#"{"mcpServers": {"fs": {"command": "npx", "args": []}}}"#).unwrap();
        assert!(a.contains_key("fs"));
        let b = parse_import(r#"{"web": {"url": "https://x.dev/mcp"}}"#).unwrap();
        assert!(b.contains_key("web"));
        assert!(parse_import("{}").is_err());
    }
}
