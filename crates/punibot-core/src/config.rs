use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::assets::BuiltinTemplates;
use crate::tools::text_file;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelApiConfig {
    pub supported_apis: Vec<String>,
    pub preferred_api: Option<String>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelPresetConfig {
    pub model: String,
    pub provider: String,
    /// Longest answer; 0: what the model allows.
    pub max_tokens: u32,
    /// 0: the model's own.
    pub context_window_tokens: u32,
    pub temperature: f64,
    pub reasoning_effort: Option<String>,
    pub supports_images: Option<bool>,
    pub api: Option<ModelApiConfig>,
    pub extra_headers: Option<HashMap<String, String>>,
    pub extra_query: Option<HashMap<String, String>>,
    pub extra_body: Option<Value>,
    /// This is no model but a combo: the presets that stand in for one another, the
    /// first one first ([`combo_models`]). Its provider is [`COMBO`], its model empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub combo: Vec<String>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// The "provider" of a combo ([`ModelPresetConfig::combo`]).
pub const COMBO: &str = "combo";

impl Default for ModelPresetConfig {
    fn default() -> Self {
        Self {
            combo: Vec::new(),
            extra: Default::default(),
            model: "gpt-4o-mini".to_string(),
            provider: "openai".to_string(),
            max_tokens: 0,
            context_window_tokens: 0,
            temperature: 0.7,
            reasoning_effort: None,
            supports_images: Some(true),
            api: None,
            extra_headers: None,
            extra_query: None,
            extra_body: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DreamConfig {
    pub enabled: bool,
    pub interval_hours: u32,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for DreamConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            enabled: false,
            interval_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentDefaults {
    /// PUNI's own folder: memory, skills, scheduled jobs, plans. (nanobot has
    /// the same key for the same thing.)
    pub workspace: String,
    /// The folder new chats work in; empty: `workspace`
    /// ([`crate::state::WorkspaceScope::from_default`]).
    pub project_folder: String,
    pub model: String,
    pub provider: String,
    pub model_preset: Option<String>,
    pub model_presets: BTreeMap<String, ModelPresetConfig>,
    pub model_call_order: Vec<String>,
    /// Presets tried in order when the active model fails (names, or inline `{model, provider}`).
    pub fallback_models: Vec<Value>,
    /// Longest answer; 0: what the model allows.
    pub max_tokens: u32,
    /// 0: the model's own.
    pub context_window_tokens: u32,
    /// The old defaults in this file were turned into 0 (see `adopt_auto_limits`).
    #[serde(default)]
    pub auto_limits: bool,
    pub temperature: f64,
    pub reasoning_effort: Option<String>,
    pub timezone: String,
    pub timezone_mode: String,
    pub session_ttl_minutes: u32,
    pub max_tool_iterations: u32,
    pub max_concurrent_subagents: u32,
    pub max_tool_result_chars: u32,
    pub provider_retry_mode: String,
    pub langfuse_enabled: bool,
    pub tool_hint_max_length: u32,
    pub disabled_skills: Vec<String>,
    pub dream: DreamConfig,
    /// Look through a chat that has gone quiet for what is worth remembering.
    pub memory_review: bool,
    /// Name a new chat after its first answer (one small model call).
    pub auto_title: bool,
    /// Preset for small helper calls (chat titles, what to remember); empty: the chat's own model.
    pub utility_model: String,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for AgentDefaults {
    fn default() -> Self {
        let tz = iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_string());
        Self {
            extra: Default::default(),
            workspace: default_workspace_dir().to_string_lossy().to_string(),
            project_folder: String::new(),
            model: "gpt-4o-mini".to_string(),
            provider: "auto".to_string(),
            model_preset: None,
            model_presets: BTreeMap::new(),
            model_call_order: Vec::new(),
            fallback_models: Vec::new(),
            max_tokens: 0,
            context_window_tokens: 0,
            auto_limits: true,
            temperature: 0.7,
            reasoning_effort: None,
            timezone: tz,
            timezone_mode: "auto".to_string(),
            session_ttl_minutes: 0,
            max_tool_iterations: 40,
            max_concurrent_subagents: 4,
            max_tool_result_chars: 32000,
            provider_retry_mode: "auto".to_string(),
            langfuse_enabled: false,
            tool_hint_max_length: 120,
            disabled_skills: Vec::new(),
            dream: DreamConfig::default(),
            memory_review: true,
            auto_title: true,
            utility_model: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentsConfig {
    pub defaults: AgentDefaults,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    pub api_key: Option<String>,
    pub api_base: Option<String>,
    pub display_name: Option<String>,
    pub thinking_style: Option<String>,
    pub use_proxy: bool,
    pub region: Option<String>,
    pub profile: Option<String>,
    pub api: Option<ModelApiConfig>,
    pub extra_headers: Option<HashMap<String, String>>,
    pub extra_query: Option<HashMap<String, String>>,
    pub extra_body: Option<Value>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HeartbeatConfig {
    pub enabled: bool,
    pub interval_s: u32,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(), enabled: true, interval_s: 1800 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayConfig {
    pub host: String,
    pub port: u16,
    pub restart_mode: String,
    pub heartbeat: HeartbeatConfig,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            host: "127.0.0.1".to_string(),
            port: 18790,
            restart_mode: "auto".to_string(),
            heartbeat: HeartbeatConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebSearchConfig {
    pub provider: String,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub max_results: u32,
    pub timeout: u32,
    /// Ask another provider when this one fails (one with a key in the
    /// environment, or a free one).
    pub fallback: bool,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            provider: "duckduckgo".to_string(),
            api_key: None,
            base_url: None,
            max_results: 5,
            timeout: 30,
            fallback: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebFetchConfig {
    pub use_jina_reader: bool,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            use_jina_reader: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WebToolsConfig {
    pub enable: bool,
    pub use_proxy: bool,
    pub user_agent: Option<String>,
    pub search: WebSearchConfig,
    pub fetch: WebFetchConfig,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for WebToolsConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            enable: true,
            use_proxy: false,
            user_agent: None,
            search: WebSearchConfig::default(),
            fetch: WebFetchConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExecToolConfig {
    pub enable: bool,
    #[serde(alias = "timeout", alias = "max_runtime")]
    pub max_runtime: u32,
    pub max_runtime_limit: u32,
    /// Seconds without output after which a session counts as idle (0 = off).
    pub idle_timeout: u32,
    /// "report" (only mention the silence) or "terminate".
    pub idle_action: String,
    #[serde(deserialize_with = "string_or_list")]
    pub path_prepend: String,
    #[serde(deserialize_with = "string_or_list")]
    pub path_append: String,
    pub sandbox: Option<String>,
    pub sandbox_launcher: Option<String>,
    pub sandbox_ro_binds: Vec<String>,
    pub sandbox_rw_binds: Vec<String>,
    pub allowed_env_keys: Vec<String>,
    pub allow_patterns: Vec<String>,
    pub deny_patterns: Vec<String>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for ExecToolConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            enable: true,
            max_runtime: 3600,
            max_runtime_limit: 86400,
            idle_timeout: 300,
            idle_action: "report".to_string(),
            path_prepend: String::new(),
            path_append: String::new(),
            sandbox: None,
            sandbox_launcher: None,
            sandbox_ro_binds: Vec::new(),
            sandbox_rw_binds: Vec::new(),
            allowed_env_keys: Vec::new(),
            allow_patterns: Vec::new(),
            deny_patterns: Vec::new(),
        }
    }
}

/// nanobot stores PATH additions as one string; older punibot builds wrote a
/// list. Accept both (and null).
fn string_or_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(match v {
        Value::String(s) => s,
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(";"),
        _ => String::new(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileToolConfig {
    pub enable: bool,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for FileToolConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(), enable: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImageGenConfig {
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    pub default_aspect_ratio: String,
    pub default_image_size: String,
    pub max_images_per_turn: u32,
    pub save_dir: String,
    pub extra_headers: Option<HashMap<String, String>>,
    pub extra_body: Option<Value>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for ImageGenConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            enabled: false,
            provider: "openai".to_string(),
            model: String::new(),
            default_aspect_ratio: "1:1".to_string(),
            default_image_size: "1024x1024".to_string(),
            max_images_per_turn: 2,
            save_dir: default_media_dir().to_string_lossy().to_string(),
            extra_headers: None,
            extra_body: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscriptionConfig {
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    pub language: Option<String>,
    pub max_duration_sec: u32,
    pub max_upload_mb: u32,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            enabled: false,
            provider: "groq".to_string(),
            model: String::new(),
            language: None,
            max_duration_sec: 300,
            max_upload_mb: 25,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CliAppsConfig {
    pub enable: bool,
    pub install_timeout: u32,
    pub run_timeout: u32,
    pub catalog_ttl_seconds: u32,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for CliAppsConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            enable: true,
            install_timeout: 300,
            run_timeout: 60,
            catalog_ttl_seconds: 3600,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ToolsConfig {
    pub restrict_to_workspace: bool,
    pub ssrf_whitelist: Vec<String>,
    pub max_session_messages_per_minute: u32,
    pub webui_allow_local_service_access: bool,
    pub webui_allow_remote_package_install: bool,
    pub web: WebToolsConfig,
    pub exec: ExecToolConfig,
    pub file: FileToolConfig,
    pub image_generation: ImageGenConfig,
    pub transcription: TranscriptionConfig,
    pub cli_apps: CliAppsConfig,
    pub my: MyToolConfig,
    pub coding: CodingToolsConfig,
    pub skills: SkillsToolConfig,
    pub mcp_servers: BTreeMap<String, Value>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// Coding helpers: project instructions, the verify gate, the plan list,
/// custom commands and installed coding CLIs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CodingToolsConfig {
    /// Read AGENTS.md, CLAUDE.md, GEMINI.md … from the repository root down to the working directory.
    pub project_instructions: bool,
    /// Run the project's quick check (cargo check, tsc, go build …) after edits, before the turn ends.
    pub verify: bool,
    /// Command that replaces the detected check; runs in the repository root.
    pub verify_command: String,
    /// Seconds a check may run.
    pub verify_timeout: u32,
    /// Extra model rounds granted to fix a failed check.
    pub verify_fix_rounds: u32,
    /// "related": once the detected check has passed, also run the tests that
    /// belong to the edited files. "off": only the check.
    pub verify_tests: String,
    /// Look at a file right after the agent changed it, and say at once when
    /// it no longer parses.
    pub check_edits: bool,
    /// The `todo_write` plan list.
    pub todo: bool,
    /// The read-only `git` tool.
    pub git: bool,
    /// The `lsp` tool (when a language server is installed).
    pub lsp: bool,
    /// The `coding_agent` tool that hands a task to an installed coding CLI (Claude Code, Codex …).
    pub cli_agents: bool,
    /// Seconds a coding CLI may work on one task.
    pub cli_agent_timeout: u32,
    /// The user's commands before/after tool calls and when a turn ends.
    pub hooks: crate::coding::hooks::HooksConfig,
    /// Copy files aside before the agent edits them, for `/rewind`.
    pub checkpoints: bool,
    /// After larger changes the agent compares its work with the request once
    /// more before it ends.
    pub double_check: bool,
    /// "auto" (no questions), "smart" (ask for shell commands that change
    /// things, coding CLIs and MCP calls) or "ask" (also file changes).
    pub approval: String,
    /// Coding CLIs whose conversations are kept in sync here (`foreign`):
    /// new ones come in as chats and imported ones get what was added there.
    /// Ids as in `coding::foreign::SOURCES` ("minimax", "claude" …).
    pub sync_sources: Vec<String>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for CodingToolsConfig {
    fn default() -> Self {
        Self {
            project_instructions: true,
            verify: true,
            verify_command: String::new(),
            verify_timeout: 180,
            verify_fix_rounds: 2,
            verify_tests: "related".into(),
            check_edits: true,
            todo: true,
            git: true,
            lsp: true,
            cli_agents: true,
            cli_agent_timeout: 1800,
            hooks: Default::default(),
            checkpoints: true,
            double_check: true,
            approval: "auto".into(),
            sync_sources: Vec::new(),
            extra: Default::default(),
        }
    }
}

/// Which skills the agent is offered (`crate::skills`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SkillsToolConfig {
    /// Also those that other coding CLIs keep in the home folder (~/.claude/skills, ~/.agents/skills …).
    pub other_clis: bool,
    /// Characters their list may take in the system prompt (0: no list).
    pub list_chars: u32,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for SkillsToolConfig {
    fn default() -> Self {
        Self { other_clis: true, list_chars: 6_000, extra: Default::default() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MyToolConfig {
    pub enable: bool,
    pub allow_set: bool,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for MyToolConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(), enable: true, allow_set: false }
    }
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            extra: Default::default(),
            restrict_to_workspace: true,
            ssrf_whitelist: Vec::new(),
            max_session_messages_per_minute: 6,
            webui_allow_local_service_access: false,
            webui_allow_remote_package_install: true,
            web: WebToolsConfig::default(),
            exec: ExecToolConfig::default(),
            file: FileToolConfig::default(),
            image_generation: ImageGenConfig::default(),
            transcription: TranscriptionConfig::default(),
            cli_apps: CliAppsConfig::default(),
            my: MyToolConfig::default(),
            coding: CodingToolsConfig::default(),
            skills: SkillsToolConfig::default(),
            mcp_servers: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct NetworkConfig {
    pub proxy: Option<String>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// Spoken replies (`tts` in config.json): ElevenLabs through the user's web
/// session (`<data>/auth/elevenlabs.json`) or an API key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TtsConfig {
    /// Master switch for spoken replies and the mascot's voice.
    pub enabled: bool,
    /// "elevenlabs" (the only provider so far).
    pub provider: String,
    /// "web" (the elevenlabs.io sign-in, imported from eleven_tts.py) or "apiKey".
    pub auth: String,
    pub api_key: Option<String>,
    pub voice_id: String,
    /// Shown next to the voice id; filled when a voice is picked from the list.
    pub voice_name: String,
    pub model_id: String,
    pub stability: f32,
    pub similarity: f32,
    /// "voice" (answers to messages spoken into the microphone), "all" (every
    /// answer in the app's chats) or "off".
    pub speak_replies: String,
    /// The mascot says its own lines out loud (each line is synthesized once, then cached).
    pub mascot_voice: bool,
    /// Characters read aloud per answer at most (the rest stays on screen).
    pub max_chars: u32,
    /// Let the model add ElevenLabs audio tags ([laughs], [whispers] …) to spoken answers (v3/v4 models).
    pub audio_tags: bool,
    /// Send a spoken message as soon as it is transcribed.
    pub auto_send: bool,
    /// Stop recording after a pause in speech.
    pub auto_stop: bool,
    /// Hands-free: after an answer to a spoken message, listen again.
    pub conversation: bool,
    /// Listen for "Hey PUNI" all the time (on this PC, with Windows' recognizer).
    pub wake: bool,
    /// "strict", "normal" or "keen": how sure it has to be.
    pub wake_sensitivity: String,
    /// Playback volume, 0..1.
    pub volume: f32,
    /// ElevenLabs speech-to-text model, used for the microphone when
    /// `tools.transcription` has no key ("" = scribe_v2).
    pub stt_model: String,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "elevenlabs".into(),
            auth: "web".into(),
            api_key: None,
            voice_id: String::new(),
            voice_name: String::new(),
            model_id: String::new(),
            stability: 0.5,
            similarity: 0.75,
            speak_replies: "voice".into(),
            mascot_voice: true,
            max_chars: 800,
            audio_tags: true,
            auto_send: true,
            auto_stop: true,
            conversation: true,
            wake: true,
            wake_sensitivity: "normal".into(),
            volume: 1.0,
            stt_model: String::new(),
            extra: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub agents: AgentsConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub gateway: GatewayConfig,
    pub tools: ToolsConfig,
    pub network: NetworkConfig,
    pub tts: TtsConfig,
    #[serde(default)]
    pub channels: BTreeMap<String, Value>,
    /// Keys punibot does not know (kept so saving never drops them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

pub fn data_dir() -> PathBuf {
    if let Ok(p) = std::env::var("PUNIBOT_HOME").or_else(|_| std::env::var("NANOBOT_HOME")) {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(dir) = test_home() {
        return dir;
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".punibot")
}

/// Tests and tools of a debug build work in a folder of their own, wherever
/// their program lies (a copied test program once wrote its settings over the
/// owner's): only the app itself uses his data.
fn test_home() -> Option<PathBuf> {
    static HOME: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        let test = cfg!(debug_assertions) && !is_app(&std::env::current_exe().unwrap_or_default());
        test.then(|| std::env::temp_dir().join(format!("punibot-test-home-{}", std::process::id())))
    });
    HOME.clone()
}

pub(crate) fn runs_as_app() -> bool {
    std::env::current_exe().is_ok_and(|exe| is_app(&exe))
}

/// `PUNI.exe`; `PUNI-3f2a91c0.exe` is a test of its crate.
fn is_app(exe: &Path) -> bool {
    exe.file_stem().is_some_and(|n| n.eq_ignore_ascii_case("puni") || n.eq_ignore_ascii_case("punibot"))
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

pub fn default_workspace_dir() -> PathBuf {
    data_dir().join("workspace")
}

pub fn webui_dir() -> PathBuf {
    data_dir().join("webui")
}

pub fn media_dir() -> PathBuf {
    data_dir().join("media")
}

pub fn default_media_dir() -> PathBuf {
    media_dir()
}

pub fn sessions_db_path() -> PathBuf {
    data_dir()
        .join("sessions")
        .join("default")
        .join("sessions.sqlite3")
}

pub fn ensure_bootstrap_files(workspace: &Path) {
    let _ = fs::create_dir_all(data_dir());
    let _ = fs::create_dir_all(webui_dir());
    let _ = fs::create_dir_all(media_dir());
    let _ = fs::create_dir_all(workspace);
    let _ = fs::create_dir_all(workspace.join("memory"));
    let _ = fs::create_dir_all(workspace.join("skills"));
    let _ = fs::create_dir_all(workspace.join("cron"));
    if let Some(parent) = sessions_db_path().parent() {
        let _ = fs::create_dir_all(parent);
    }

    for rel in ["AGENTS.md", "SOUL.md", "USER.md", "memory/MEMORY.md"] {
        let dest = workspace.join(rel);
        // The text an older version put there, never touched by anybody.
        let old = || {
            let words = |b: &[u8]| String::from_utf8_lossy(b).split_whitespace().collect::<Vec<_>>().join(" ");
            let legacy = BuiltinTemplates::get(&format!("legacy/nanobot-{rel}"))?;
            Some(words(&fs::read(&dest).ok()?) == words(legacy.data.as_ref()))
        };
        if !dest.exists() || old() == Some(true) {
            if let Some(file) = BuiltinTemplates::get(rel) {
                let _ = fs::write(&dest, file.data.as_ref());
            }
        }
    }
}

/// The settings PUNI starts with. When config.json cannot be used these are the
/// last good ones, or the defaults, and [`trouble`] tells the user.
pub fn load_config() -> Config {
    let (found, trouble) = load_from(&config_path());
    if let Some(t) = trouble {
        eprintln!("config.json: {}", t.text());
        troubles().push(t);
    }
    ready(found)
}

/// Reads config.json again, for `/restart`, with a word on what had to be left
/// out of it. `Err`: nothing of it can be used, and why; the settings PUNI is
/// running with stay.
pub fn reload_config() -> Result<(Config, Option<String>), String> {
    let (found, trouble) = reload_from(&config_path()).map_err(|why| why.text())?;
    let left_out = trouble.map(|t| t.text()).or_else(|| found.left_out());
    Ok((ready(found), left_out))
}

/// The settings for a program that only looks at them (`PUNI trigger`): it
/// writes nothing, neither defaults nor copies.
pub fn peek_config() -> Config {
    let path = config_path();
    let read = |path: &Path| read_settings(path).ok().flatten().map(|(_, found)| found.cfg);
    let mut cfg = read(&path).or_else(|| read(&last_good(&path))).unwrap_or_default();
    fill(&mut cfg);
    cfg
}

/// What the text of a settings file says.
#[derive(Default)]
struct Found {
    cfg: Config,
    /// Values of the wrong type, by their dotted paths.
    dropped: Vec<String>,
    /// Not saved as UTF-8: letters with accents are wrong.
    garbled: bool,
}

impl Found {
    fn left_out(&self) -> Option<String> {
        let list = self.dropped.join(", ");
        let values = (!self.dropped.is_empty()).then(|| say!("Some values in it could not be read, so their defaults are used: {list}.", "Một số giá trị trong tệp không đọc được nên đang dùng mặc định: {list}."));
        let letters = self.garbled.then(|| say!("It was not saved as UTF-8, so letters with accents in it may be wrong.", "Tệp không được lưu ở dạng UTF-8 nên chữ có dấu trong đó có thể bị sai."));
        let both: Vec<String> = values.into_iter().chain(letters).collect();
        (!both.is_empty()).then(|| both.join(" "))
    }
}

/// Why nothing of a settings file can be used. The words are made when they are
/// shown: at the start PUNI does not know yet which language the user reads.
#[derive(Debug, Clone)]
enum Unread {
    /// There is no such file.
    Gone,
    Shut(Arc<std::io::Error>),
    /// Empty, or nothing but zeros.
    Blank,
    Json(Arc<serde_json::Error>),
    /// The JSON is right, and no settings can be made of it.
    Unfit(Arc<serde_json::Error>),
    /// Something else than settings.
    Other,
}

impl Unread {
    fn text(&self) -> String {
        match self {
            Unread::Gone => say!("the file is not there", "tệp không còn ở đó"),
            Unread::Shut(e) => say!("it cannot be opened: {}", "không mở được: {}", text_file::explain_to_user(e)),
            Unread::Blank => say!("it is empty, maybe because the PC went off while it was being written", "tệp trống rỗng, có thể do máy tắt đột ngột lúc đang ghi"),
            Unread::Json(e) => {
                let (line, column, all) = (e.line(), e.column(), e.to_string());
                let what = all.split(" at line ").next().unwrap_or("");
                say!("the JSON is wrong near line {line}, column {column} ({what})", "JSON bị sai ở gần dòng {line}, cột {column} ({what})")
            }
            Unread::Unfit(e) => say!("no settings can be made of what it holds ({e})", "không ghép được nội dung trong đó thành cài đặt ({e})"),
            Unread::Other => say!("what it holds are no settings", "nội dung trong đó không phải là cài đặt"),
        }
    }
}

fn blank(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| *b == 0 || b.is_ascii_whitespace())
}

fn understand(bytes: &[u8]) -> Result<Found, Unread> {
    if blank(bytes) {
        return Err(Unread::Blank);
    }
    // Notepad and PowerShell may save UTF-8 with a byte order mark, UTF-16, or
    // the old code page of the PC.
    let (text, enc) = text_file::decode(bytes).map_err(|_| Unread::Other)?;
    let v: Value = serde_json::from_str(text_file::readable(text).trim_start_matches('\u{feff}')).map_err(|e| Unread::Json(Arc::new(e)))?;
    if !v.is_object() {
        return Err(Unread::Other);
    }
    let (cfg, dropped, _) = read_value(v).map_err(|e| Unread::Unfit(Arc::new(e)))?;
    Ok(Found { cfg, dropped, garbled: matches!(enc, text_file::Encoding::Bytes | text_file::Encoding::Broken) })
}

/// Reads a settings file. `Ok(None)`: there is none. `Err`: it is there, but
/// nothing of it can be used; with what it holds, when it could be opened.
#[allow(clippy::type_complexity)]
fn read_settings(path: &Path) -> Result<Option<(Vec<u8>, Found)>, (Option<Vec<u8>>, Unread)> {
    match text_file::read_if_there(path) {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => match understand(&bytes) {
            Ok(found) => Ok(Some((bytes, found))),
            Err(why) => Err((Some(bytes), why)),
        },
        Err(e) => Err((None, Unread::Shut(Arc::new(e)))),
    }
}

/// What the running settings were made from.
enum Basis {
    /// This text, or it was written from them: it may be written over.
    Text(Vec<u8>),
    /// Nothing of the file could be read, and they are the default ones.
    Defaults,
}

/// By settings file. What lies in one beyond this was put there by somebody
/// else. Held while a settings file is read or written.
static BASIS: Mutex<BTreeMap<PathBuf, Basis>> = Mutex::new(BTreeMap::new());

fn basis() -> MutexGuard<'static, BTreeMap<PathBuf, Basis>> {
    BASIS.lock().unwrap_or_else(|p| p.into_inner())
}

/// The newest settings that were read or written whole, kept beside the file.
fn last_good(path: &Path) -> PathBuf {
    path.with_file_name("config.last-good.json")
}

fn keep_good(path: &Path, bytes: &[u8]) {
    let good = last_good(path);
    if fs::read(&good).ok().as_deref() != Some(bytes) {
        let _ = fs::write(&good, bytes);
    }
}

/// Keeps what somebody wrote into the file as `config.<what>-<time>.json`, and
/// makes sure that the copy holds it. The same text is kept once: the second
/// value says whether this one is new.
fn keep_copy(path: &Path, what: &str, bytes: &[u8]) -> std::io::Result<(PathBuf, bool)> {
    let start = format!("config.{what}-");
    let ours = |p: &Path| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(&start) && n.ends_with(".json"));
    let holds = |p: &Path| fs::metadata(p).is_ok_and(|m| m.len() == bytes.len() as u64) && fs::read(p).is_ok_and(|b| b == bytes);
    let beside = fs::read_dir(path.parent().unwrap_or(path)).into_iter().flatten().flatten().map(|e| e.path());
    if let Some(copy) = beside.into_iter().find(|p| ours(p) && holds(p)) {
        return Ok((copy, false));
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut copy = path.with_file_name(format!("{start}{stamp}.json"));
    if copy.exists() {
        copy = path.with_file_name(format!("{start}{stamp}-{}.json", &uuid::Uuid::new_v4().simple().to_string()[..6]));
    }
    fs::write(&copy, bytes)?;
    if holds(&copy) { Ok((copy, true)) } else { Err(std::io::Error::other("the copy is not whole")) }
}

/// Goes by what the file says. What is not whole is copied before a save loses it.
fn take(basis: &mut BTreeMap<PathBuf, Basis>, path: &Path, bytes: Vec<u8>, found: &Found) -> Option<PathBuf> {
    let whole = found.dropped.is_empty() && !found.garbled;
    if whole {
        keep_good(path, &bytes);
    }
    let copy = if whole { None } else { keep_copy(path, "broken", &bytes).ok().map(|(copy, _)| copy) };
    if whole || copy.is_some() {
        basis.insert(path.to_path_buf(), Basis::Text(bytes));
    } else {
        basis.remove(path);
    }
    copy
}

fn load_from(path: &Path) -> (Found, Option<Trouble>) {
    let mut basis = basis();
    match read_settings(path) {
        Ok(None) => {
            drop(basis);
            // Taken away, by hand or by an antivirus: what it held last goes on.
            if let Ok(Some((bytes, found))) = read_settings(&last_good(path)) {
                if found.left_out().is_some() {
                    let _ = keep_copy(path, "backup", &bytes);
                }
                let _ = save_to(path, &found.cfg);
                return (found, Some(Trouble::Gone));
            }
            let first = Found::default();
            let _ = save_to(path, &first.cfg);
            (first, None)
        }
        Ok(Some((bytes, found))) => {
            let copy = take(&mut basis, path, bytes, &found);
            let trouble = found.left_out().map(|_| Trouble::Partly { dropped: found.dropped.clone(), garbled: found.garbled, copy });
            (found, trouble)
        }
        Err((bytes, why)) => {
            let copy = bytes.filter(|b| !blank(b)).and_then(|b| keep_copy(path, "broken", &b).ok()).map(|(copy, _)| copy);
            let good = read_settings(&last_good(path)).ok().flatten();
            let trouble = Trouble::Unread { why, copy, last_good: good.is_some() };
            let (from, found) = match good {
                Some((bytes, found)) => (Basis::Text(bytes), found),
                None => (Basis::Defaults, Found::default()),
            };
            basis.insert(path.to_path_buf(), from);
            (found, Some(trouble))
        }
    }
}

fn reload_from(path: &Path) -> Result<(Found, Option<Trouble>), Unread> {
    let mut basis = basis();
    match read_settings(path) {
        Ok(Some((bytes, found))) => {
            take(&mut basis, path, bytes, &found);
            Ok((found, None))
        }
        // The default settings are no answer to that: PUNI is running with others.
        Ok(None) if !matches!(read_settings(&last_good(path)), Ok(Some(_))) => Err(Unread::Gone),
        Ok(None) => {
            drop(basis);
            Ok(load_from(path))
        }
        Err((_, why)) => Err(why),
    }
}

/// Settings that were read, with all that belongs to them in place.
fn ready(found: Found) -> Config {
    let Found { mut cfg, dropped, .. } = found;
    *LOAD_WARNINGS.lock().unwrap_or_else(|p| p.into_inner()) = dropped;
    fill(&mut cfg);
    ensure_bootstrap_files(&PathBuf::from(&cfg.agents.defaults.workspace));
    cfg
}

fn fill(cfg: &mut Config) {
    adopt_auto_limits(cfg);
    if cfg.agents.defaults.workspace.trim().is_empty() {
        cfg.agents.defaults.workspace = default_workspace_dir().to_string_lossy().to_string();
    }
}

/// What went wrong with config.json.
enum Trouble {
    /// It was not there any more, and the last good settings were put back.
    Gone,
    /// PUNI started without it: with the last good settings, or the default ones.
    Unread { why: Unread, copy: Option<PathBuf>, last_good: bool },
    /// PUNI started with what could be read of it.
    Partly { dropped: Vec<String>, garbled: bool, copy: Option<PathBuf> },
    /// Somebody else had changed it since PUNI read it, and the settings were
    /// saved over that; this is what he wrote.
    Replaced(PathBuf),
    Unsaved(String),
    /// Changed while a command ran, and in part put back (`rules::net`).
    PutBack(String),
}

impl Trouble {
    fn text(&self) -> String {
        let kept = |copy: &Option<PathBuf>| copy.as_ref().map(|c| say!("\n\nWhat the file held is kept as {}.", "\n\nNội dung của tệp đó được giữ ở {}.", c.display())).unwrap_or_default();
        match self {
            Trouble::Gone => say!(
                "The settings file config.json was not there any more (an antivirus or a cleaning program may have taken it away), so PUNI has gone back to the last good settings: keys and models are still there. If you deleted it to start anew, quit PUNI and delete both config.json and config.last-good.json.",
                "Tệp cài đặt config.json không còn ở đó nữa (có thể bị phần mềm diệt virus hoặc dọn máy lấy mất), nên PUNI dùng lại bản cài đặt tốt gần nhất: khoá API và model vẫn còn. Nếu bạn cố ý xoá để cài đặt lại từ đầu, hãy thoát PUNI rồi xoá cả config.json lẫn config.last-good.json."
            ),
            Trouble::Unread { why, copy, last_good } => {
                let runs = if *last_good {
                    say!("PUNI is running with the last good settings, so keys and models are still there.", "PUNI đang chạy với bản cài đặt tốt gần nhất, nên khoá API và model vẫn còn.")
                } else {
                    say!("PUNI is running with the default settings: your keys, models and switches are not in use now.", "PUNI đang chạy với cài đặt mặc định: khoá API, model và các công tắc của bạn hiện chưa được dùng.")
                };
                let (why, kept) = (why.text(), kept(copy));
                say!("The settings file config.json could not be read: {why}.\n\n{runs} To use your file, put it right and type /restart in a chat.{kept}", "Không đọc được tệp cài đặt config.json: {why}.\n\n{runs} Muốn dùng lại tệp của bạn, hãy sửa chỗ sai rồi gõ /restart trong chat.{kept}")
            }
            Trouble::Partly { dropped, garbled, copy } => {
                let what = Found { dropped: dropped.clone(), garbled: *garbled, ..Default::default() }.left_out().unwrap_or_default();
                let kept = kept(copy);
                say!("Not all of the settings file config.json could be read. {what}{kept}", "Tệp cài đặt config.json có chỗ không đọc được. {what}{kept}")
            }
            Trouble::Replaced(copy) => {
                let copy = copy.display();
                say!(
                    "The settings file config.json had been changed outside PUNI, and PUNI has just saved its own settings over it. The changed file is kept as {copy}: copy what you need from it into config.json, then type /restart in a chat.",
                    "Tệp cài đặt config.json đã bị sửa ở ngoài PUNI, và PUNI vừa lưu cài đặt của mình đè lên. Bản đã sửa được giữ ở {copy}: hãy chép phần cần dùng từ đó vào config.json rồi gõ /restart trong chat."
                )
            }
            Trouble::Unsaved(why) => say!("The last change to the settings could not be saved: {why}", "Thay đổi vừa rồi trong cài đặt chưa lưu được: {why}"),
            Trouble::PutBack(text) => text.clone(),
        }
    }
}

/// What the user has not read yet, oldest first.
static TROUBLES: Mutex<Vec<Trouble>> = Mutex::new(Vec::new());

fn troubles() -> MutexGuard<'static, Vec<Trouble>> {
    TROUBLES.lock().unwrap_or_else(|p| p.into_inner())
}

/// What is wrong with config.json, in words for the user, until
/// [`trouble_read`]. Most who save settings have no place to say it.
pub fn trouble() -> Option<String> {
    troubles().first().map(Trouble::text)
}

/// Tells the user in the same way that `rules::net` has put back a part of
/// config.json: nobody waits for the command that ran meanwhile.
pub(crate) fn tell_put_back(text: String) {
    troubles().push(Trouble::PutBack(text));
}

/// What config.json held before `rules::net` put a part of it back: it may be
/// the user's own work.
pub(crate) fn keep_edited(bytes: &[u8]) -> Option<PathBuf> {
    if blank(bytes) { None } else { keep_copy(&config_path(), "edited", bytes).ok().map(|(copy, _)| copy) }
}

/// The user has read what [`trouble`] says.
pub fn trouble_read() {
    let mut all = troubles();
    if !all.is_empty() {
        all.remove(0);
    }
}

/// Every file saved by an earlier version holds 8192 and 128000, the defaults
/// of that time, for the default model and each preset. Nobody chose them, so
/// they become 0, automatic. Once per file: whoever picks one of these numbers
/// later means it.
fn adopt_auto_limits(cfg: &mut Config) {
    // 120 s for a command and 600 s at most were written into every file as
    // well: builds, tests and servers were ended in the middle. No page of the
    // app has ever offered these two, so nobody chose them either.
    let ex = &mut cfg.tools.exec;
    if (ex.max_runtime, ex.max_runtime_limit) == (120, 600) {
        let d = ExecToolConfig::default();
        (ex.max_runtime, ex.max_runtime_limit) = (d.max_runtime, d.max_runtime_limit);
    }
    let d = &mut cfg.agents.defaults;
    if std::mem::replace(&mut d.auto_limits, true) {
        return;
    }
    let own = std::iter::once((&mut d.max_tokens, &mut d.context_window_tokens));
    for (max, window) in own.chain(d.model_presets.values_mut().map(|p| (&mut p.max_tokens, &mut p.context_window_tokens))) {
        if *max == 8192 {
            *max = 0;
        }
        if *window == 128_000 {
            *window = 0;
        }
    }
}

/// Settings that `load_config` had to ignore (wrong type, …), for the UI.
pub static LOAD_WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Settings that are read under several names: where they stand, and their names
/// with PUNI's own first (each `alias` of the structs above).
const NAMES: &[(&str, &[&str])] = &[("/tools/exec", &["maxRuntime", "max_runtime", "timeout"])];

/// Leaves each of them under PUNI's own name. serde takes a section that holds
/// two of the names for an error, and the settings PUNI wrote hold its own:
/// nanobot's `timeout` added by hand once cost all the others.
fn one_name_each(v: &mut Value) {
    for (at, names) in NAMES {
        let Some(section) = v.pointer_mut(at).and_then(Value::as_object_mut) else { continue };
        let own = names.iter().filter_map(|n| section.remove(*n)).reduce(|own, other| if own.is_null() { other } else { own });
        if let Some(own) = own {
            section.insert(names[0].to_string(), own);
        }
    }
}

/// Read a config, keeping everything that parses: a value of the wrong type
/// (say a string where a number belongs) drops only that value, not the
/// whole file. Returns the config and the dotted paths that were dropped.
pub fn config_from_value_lenient(v: Value) -> (Config, Vec<String>) {
    match read_value(v) {
        Ok((cfg, dropped, _)) => (cfg, dropped),
        Err(e) => (Config::default(), vec![e.to_string()]),
    }
}

/// [`config_from_value_lenient`], with what was kept of `v`. `Err`: no settings
/// can be made of it at all. Default ones in their place would pass for what the
/// file says, and the next save would write them over it.
fn read_value(mut v: Value) -> Result<(Config, Vec<String>, Value), serde_json::Error> {
    one_name_each(&mut v);
    if let Ok(c) = serde_json::from_value::<Config>(v.clone()) {
        return Ok((c, Vec::new(), v));
    }
    fn fits(path: &[String], val: &Value) -> bool {
        serde_json::from_value::<Config>(wrap(path, val.clone())).is_ok()
    }
    fn wrap(path: &[String], val: Value) -> Value {
        path.iter().rev().fold(val, |acc, k| {
            let mut m = serde_json::Map::new();
            m.insert(k.clone(), acc);
            Value::Object(m)
        })
    }
    fn prune(path: &mut Vec<String>, val: Value, dropped: &mut Vec<String>) -> Option<Value> {
        if fits(path, &val) {
            return Some(val);
        }
        match val {
            // (Six deep lies a value of one model: `agents.defaults.modelPresets.x.maxTokens`.
            // An object where a number belongs is wrong as a whole.)
            Value::Object(map) if path.len() < 6 && fits(path, &Value::Object(Default::default())) => {
                let mut kept = Value::Object(Default::default());
                for (k, child) in map {
                    path.push(k.clone());
                    let child = prune(path, child, dropped);
                    path.pop();
                    // Each may be right by itself and wrong beside the others.
                    if let Some(child) = child {
                        kept[k.as_str()] = child;
                        if !fits(path, &kept) {
                            if let Some(m) = kept.as_object_mut() {
                                m.remove(&k);
                            }
                            dropped.push(path.iter().chain([&k]).cloned().collect::<Vec<_>>().join("."));
                        }
                    }
                }
                Some(kept)
            }
            _ => {
                dropped.push(path.join("."));
                None
            }
        }
    }
    let mut dropped = Vec::new();
    let kept = prune(&mut Vec::new(), v, &mut dropped).unwrap_or(Value::Null);
    Ok((serde_json::from_value(kept.clone())?, dropped, kept))
}

/// `~/.nanobot/config.json`, nanobot's own config (same camelCase format).
pub fn nanobot_config_path() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".nanobot").join("config.json")
}

/// What an import from nanobot would bring over.
#[derive(Debug, Clone, Default)]
pub struct ImportPreview {
    pub providers: Vec<String>,
    pub model: String,
    pub presets: Vec<String>,
    pub channels: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub workspace: String,
}

/// Which parts of nanobot's config to bring over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportChoice {
    /// Providers (keys, bases), the default model, model presets, proxy.
    pub models: bool,
    pub channels: bool,
    pub mcp: bool,
    /// Tool settings (web search keys, exec rules, image generation, …).
    pub tools: bool,
    /// Use nanobot's workspace folder (memory, skills, cron jobs) as is.
    pub workspace: bool,
}

/// Something is entered in it. nanobot writes down every provider it knows.
fn set_up(p: &ProviderConfig) -> bool {
    let text = [&p.api_key, &p.api_base, &p.region, &p.profile].into_iter().any(|v| has_text(v.as_deref()));
    let maps = [&p.extra_headers, &p.extra_query].into_iter().flatten().any(|m| !m.is_empty());
    text || maps || p.use_proxy || p.extra_body.clone().and_then(filled).is_some()
}

/// The same for a channel: it is on, or has all it needs to run.
fn channel_set_up(name: &str, section: &Value) -> bool {
    section["enabled"] == true || channel_whole(name, section)
}

fn channel_whole(name: &str, section: &Value) -> bool {
    use crate::channels::settings as chs;
    let (Some(section), Some(m)) = (section.as_object(), chs::manifest(name)) else { return false };
    !(m.requirements.is_empty() && m.required_fields.is_empty()) && chs::missing_requirements(&m, section).is_empty()
}

fn server_set_up(srv: &Value) -> bool {
    ["command", "url"].iter().any(|k| has_text(srv[*k].as_str()))
}

/// `v` without what is empty in it.
fn filled(v: Value) -> Option<Value> {
    match v {
        Value::Null => None,
        Value::String(s) if s.trim().is_empty() => None,
        Value::Array(a) if a.is_empty() => None,
        Value::Object(m) => {
            let m: serde_json::Map<String, Value> = m.into_iter().filter_map(|(k, v)| Some((k, filled(v)?))).collect();
            (!m.is_empty()).then_some(Value::Object(m))
        }
        v => Some(v),
    }
}

/// nanobot writes `lmStudio` where the registry has `lm_studio`.
fn registry_name(name: &str) -> String {
    let snake: String = name.chars().flat_map(|c| c.is_ascii_uppercase().then_some('_').into_iter().chain(c.to_lowercase())).collect();
    find_provider_spec(name).or_else(|| find_provider_spec(&snake)).map_or_else(|| name.to_string(), |s| s.name.to_string())
}

/// Puts nanobot's model presets where PUNI has them, `agents.defaults`: nanobot
/// keeps them at the top of its file, older versions there.
fn presets_in_place(v: &mut Value) {
    let mut all = serde_json::Map::new();
    for at in ["/agents/defaults", ""] {
        let Some(section) = v.pointer_mut(at).and_then(Value::as_object_mut) else { continue };
        for key in ["model_presets", "modelPresets"] {
            if let Some(Value::Object(presets)) = section.remove(key) {
                all.extend(presets);
            }
        }
    }
    for preset in all.values_mut().filter_map(Value::as_object_mut) {
        // What nanobot takes where nothing is said.
        preset.entry("provider").or_insert_with(|| "auto".into());
    }
    if !all.is_empty() {
        deep_merge(v, serde_json::json!({ "agents": { "defaults": { "modelPresets": all } } }));
    }
}

/// nanobot's settings with only those providers, channels, … that are really set
/// up there, and what its file says (`Config` holds a default for the rest).
fn read_other_config(path: &Path) -> Result<(Config, Value), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("not valid JSON: {e}"))?;
    presets_in_place(&mut v);
    let (mut cfg, _, said) = read_value(v).map_err(|e| Unread::Unfit(Arc::new(e)).text())?;
    adopt_auto_limits(&mut cfg);
    cfg.providers = std::mem::take(&mut cfg.providers).into_iter().filter(|(_, p)| set_up(p)).map(|(name, p)| (registry_name(&name), p)).collect();
    let d = &mut cfg.agents.defaults;
    d.provider = registry_name(&d.provider);
    d.model_presets.retain(|_, p| !p.model.trim().is_empty());
    d.model_presets.values_mut().for_each(|p| p.provider = registry_name(&p.provider));
    // (`sendProgress` and the like stand beside the channels.)
    cfg.channels.retain(|name, v| !v.is_object() || channel_set_up(name, v));
    cfg.tools.mcp_servers.retain(|_, srv| server_set_up(srv));
    Ok((cfg, said))
}

pub fn preview_nanobot_import(path: &Path) -> Result<ImportPreview, String> {
    let (n, said) = read_other_config(path)?;
    let d = &n.agents.defaults;
    let main = d.model_preset.as_ref().and_then(|name| d.model_presets.get(name)).map(|p| &p.model);
    let unnamed = said.pointer("/agents/defaults/model").map(|_| &d.model);
    Ok(ImportPreview {
        providers: n.providers.keys().cloned().collect(),
        model: main.or(unnamed).cloned().unwrap_or_else(|| "—".into()),
        presets: d.model_presets.keys().cloned().collect(),
        channels: n.channels.iter().filter(|(_, v)| v.is_object()).map(|(k, _)| k.clone()).collect(),
        mcp_servers: n.tools.mcp_servers.keys().cloned().collect(),
        workspace: d.workspace.clone(),
    })
}

/// Merge the chosen parts of nanobot's config into `current`. What is set up in
/// nanobot goes over what is here ([`import_replaces`] says what that is); what
/// is empty or switched off there does not, and settings only punibot has stay.
pub fn import_from_nanobot(path: &Path, current: &Config, choice: ImportChoice) -> Result<Config, String> {
    let (n, said) = read_other_config(path)?;
    let mut out = current.clone();
    if choice.models {
        for (name, theirs) in &n.providers {
            // (`my-gateway` and `my_gateway` are one.)
            let name = custom_provider(current, name).unwrap_or(name);
            let ready = |p: &ProviderConfig| (has_text(p.api_key.as_deref()) || has_text(p.api_base.as_deref())) && has_address(find_provider_spec(name), p.api_base.as_deref());
            // Whole or not at all: a key and an address of two sources would
            // send the key to somebody else.
            let loses = current.providers.get(name).is_some_and(|here| has_text(here.api_key.as_deref()) && !has_text(theirs.api_key.as_deref()) || ready(here) && !ready(theirs));
            if !loses {
                out.providers.insert(name.clone(), theirs.clone());
            }
        }
        if has_text(n.network.proxy.as_deref()) {
            out.network.proxy = n.network.proxy.clone();
        }
        out.network.extra.extend(n.network.extra.clone());
        let d = &n.agents.defaults;
        let o = &mut out.agents.defaults;
        o.model_presets.extend(d.model_presets.clone());
        if !d.model_call_order.is_empty() {
            o.model_call_order = d.model_call_order.clone();
        }
        let main = d.model_preset.as_deref().filter(|name| o.model_presets.contains_key(*name));
        if let Some(name) = main {
            set_main_model(&mut out, name);
        } else if has_text(said.pointer("/agents/defaults/model").and_then(Value::as_str)) {
            // nanobot runs on a model without a name: it gets one here
            // (`adopt_main_model`), and is the main one unless there is one.
            let mut with = out.clone();
            let o = &mut with.agents.defaults;
            o.model_preset = None;
            (o.model, o.provider) = (d.model.clone(), d.provider.clone());
            (o.max_tokens, o.context_window_tokens, o.temperature, o.reasoning_effort) = (d.max_tokens, d.context_window_tokens, d.temperature, d.reasoning_effort.clone());
            adopt_main_model(&mut with);
            if main_model(&out).is_none() {
                out = with;
            } else {
                out.agents.defaults.model_presets = with.agents.defaults.model_presets;
            }
        }
    }
    if choice.channels {
        for (k, v) in &n.channels {
            let mut v = v.clone();
            // nanobot writes its defaults down too, and with this one everybody
            // in a Slack workspace gets in. Who wants that picks it in PUNI.
            if k == "slack" && v["dm"]["policy"] == "open" {
                if let Some(dm) = v["dm"].as_object_mut() {
                    dm.remove("policy");
                }
            }
            let loses = current.channels.get(k).is_some_and(|here| !v.is_object() || here["enabled"] == true && v["enabled"] != true || channel_whole(k, here) && !channel_whole(k, &v));
            if !loses {
                out.channels.insert(k.clone(), v);
            }
        }
    }
    if choice.tools {
        out.tools = joined_tools(&current.tools, &n.tools, said.get("tools").cloned().unwrap_or_default())?;
    }
    if choice.mcp {
        for (name, srv) in &n.tools.mcp_servers {
            let loses = current.tools.mcp_servers.get(name).is_some_and(|here| crate::mcp::is_disabled(srv) && !crate::mcp::is_disabled(here));
            if !loses {
                out.tools.mcp_servers.insert(name.clone(), srv.clone());
            }
        }
    }
    if choice.workspace && !n.agents.defaults.workspace.trim().is_empty() {
        out.agents.defaults.workspace = expand_home(&n.agents.defaults.workspace);
    }
    Ok(out)
}

/// The tool settings here with those that nanobot's file holds (`said`, read as
/// `theirs`) over them, key by key: what only PUNI has stays. The MCP servers
/// are a choice of their own.
fn joined_tools(here: &ToolsConfig, theirs: &ToolsConfig, said: Value) -> Result<ToolsConfig, String> {
    let Some(Value::Object(mut said)) = filled(said) else { return Ok(here.clone()) };
    said.remove("mcpServers");
    let mut all = serde_json::to_value(here).map_err(|e| e.to_string())?;
    let d = ExecToolConfig::default();
    // Its limits of commands that nobody chose: 120 and 600 (`adopt_auto_limits`),
    // and the 60 seconds of its older versions, in which no build ends.
    if (theirs.exec.max_runtime, theirs.exec.max_runtime_limit) == (d.max_runtime, d.max_runtime_limit) || theirs.exec.max_runtime == 60 {
        if let Some(exec) = said.get_mut("exec").and_then(Value::as_object_mut) {
            exec.remove("maxRuntime");
            exec.remove("maxRuntimeLimit");
        }
    }
    for (what, on) in [("imageGeneration", here.image_generation.enabled), ("transcription", here.transcription.enabled)] {
        if on && said.get(what).is_some_and(|s| s["enabled"] == false) {
            said.remove(what);
        }
    }
    // The search service, its address and its key belong together: a key goes to
    // no other service than its own.
    let own = |s: &WebSearchConfig| has_text(s.api_key.as_deref()) || has_text(s.base_url.as_deref());
    if own(&theirs.web.search) {
        let search = &mut all["web"]["search"];
        search["provider"] = theirs.web.search.provider.clone().into();
        (search["apiKey"], search["baseUrl"]) = (Value::Null, Value::Null);
    } else if own(&here.web.search) {
        if let Some(search) = said.get_mut("web").and_then(|w| w.get_mut("search")).and_then(Value::as_object_mut) {
            search.remove("provider");
        }
    }
    deep_merge(&mut all, Value::Object(said));
    serde_json::from_value(all).map_err(|e| format!("tools: {e}"))
}

/// What the owner has set up in `now` and would find changed in `next`, in his
/// words: said before an import takes its place.
pub fn import_replaces(now: &Config, next: &Config) -> Vec<String> {
    fn differ<T: Serialize>(a: &T, b: Option<&T>) -> bool {
        b.is_some_and(|b| serde_json::to_value(a).ok() != serde_json::to_value(b).ok())
    }
    // The values under `now` that were chosen here and are others in `next`.
    fn changed(path: &str, now: &Value, next: &Value, usual: &Value, out: &mut Vec<String>) {
        if let (Some(a), Some(b)) = (now.as_object(), next.as_object()) {
            for (k, v) in a {
                let path = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                changed(&path, v, b.get(k).unwrap_or(&Value::Null), usual.get(k).unwrap_or(&Value::Null), out);
            }
        } else if now != next && (now != usual || path == "restrictToWorkspace") {
            out.push(path.to_string());
        }
    }
    let mut out = Vec::new();
    for (name, p) in now.providers.iter().filter(|(_, p)| set_up(p)) {
        if differ(p, next.providers.get(name)) {
            let name = provider_label(name);
            out.push(say!("key and address of {name}", "khoá và địa chỉ của {name}"));
        }
    }
    let (d, n) = (&now.agents.defaults, &next.agents.defaults);
    for (name, p) in &d.model_presets {
        if differ(p, n.model_presets.get(name)) {
            out.push(say!("model {name}", "model {name}"));
        }
    }
    if let (Some(old), Some(new)) = (main_model(now), main_model(next)) {
        if old != new {
            out.push(say!("main model ({new} instead of {old})", "model chính ({new} thay cho {old})"));
        }
    }
    if has_text(now.network.proxy.as_deref()) && now.network.proxy != next.network.proxy {
        out.push("proxy".to_string());
    }
    for (name, section) in now.channels.iter().filter(|(_, v)| v.is_object()) {
        let matter = section["enabled"] == true || filled(section.clone()).is_some_and(|s| s.as_object().is_some_and(|s| s.keys().any(|k| k != "enabled")));
        if matter && differ(section, next.channels.get(name)) {
            let name = crate::channels::settings::manifest(name).map_or(name.clone(), |m| m.display_name);
            out.push(say!("channel {name}", "kênh {name}"));
        }
    }
    for (name, srv) in &now.tools.mcp_servers {
        if differ(srv, next.tools.mcp_servers.get(name)) {
            out.push(say!("MCP server {name}", "máy chủ MCP {name}"));
        }
    }
    let tools = |t: &ToolsConfig| serde_json::to_value(ToolsConfig { mcp_servers: BTreeMap::new(), ..t.clone() }).unwrap_or_default();
    let mut keys = Vec::new();
    changed("", &tools(&now.tools), &tools(&next.tools), &tools(&ToolsConfig::default()), &mut keys);
    if !keys.is_empty() {
        let keys = keys.join(", ");
        out.push(say!("tool settings ({keys})", "cài đặt công cụ ({keys})"));
    }
    if d.workspace != n.workspace {
        let old = &d.workspace;
        out.push(say!("PUNI's own folder ({old})", "thư mục riêng của PUNI ({old})"));
    }
    out
}

/// `~/x` → the home folder (nanobot configs often use it).
fn expand_home(p: &str) -> String {
    match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        Some(rest) => dirs::home_dir().map(|h| h.join(rest).to_string_lossy().to_string()).unwrap_or_else(|| p.to_string()),
        None => p.to_string(),
    }
}

/// Save `cfg`, keeping the previous file as `config.backup-<time>.json`.
pub fn save_config_with_backup(cfg: &Config) -> std::io::Result<PathBuf> {
    let path = config_path();
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let backup = path.with_file_name(format!("config.backup-{stamp}.json"));
    if path.is_file() {
        fs::copy(&path, &backup)?;
    }
    save_config(cfg)?;
    Ok(backup)
}

/// Saves the settings. What somebody else has written into the file since PUNI
/// read it is copied first; where that cannot be done nothing is saved.
/// [`trouble`] tells the user of both.
pub fn save_config(cfg: &Config) -> std::io::Result<()> {
    let saved = save_to(&config_path(), cfg);
    let mut troubles = troubles();
    troubles.retain(|t| !matches!(t, Trouble::Unsaved(_)));
    match saved {
        Ok(replaced) => {
            troubles.extend(replaced.map(Trouble::Replaced));
            Ok(())
        }
        Err(e) => {
            troubles.push(Trouble::Unsaved(e.to_string()));
            Err(e)
        }
    }
}

/// Returns the copy that was made of what somebody else wrote there.
fn save_to(path: &Path, cfg: &Config) -> std::io::Result<Option<PathBuf>> {
    let mut basis = basis();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(std::io::Error::other)?;
    let there = text_file::read_if_there(path).map_err(|e| {
        let why = text_file::explain_to_user(&e);
        std::io::Error::new(e.kind(), say!("config.json cannot be opened: {why}", "không mở được config.json: {why}"))
    })?;
    let mut replaced = None;
    if let Some(there) = there.filter(|t| !blank(t) && t.as_slice() != json.as_bytes()) {
        let from = basis.get(path);
        if !matches!(from, Some(Basis::Text(t)) if *t == there) {
            let good = understand(&there).is_ok();
            // Its keys and models are not in the running settings.
            if good && matches!(from, Some(Basis::Defaults)) {
                return Err(std::io::Error::other(say!(
                    "PUNI could not read config.json when it started, but can now. Type /restart in a chat to use it, then make the change again",
                    "lúc khởi động PUNI không đọc được config.json, giờ thì đọc được. Hãy gõ /restart trong chat để dùng lại tệp đó, rồi đổi cài đặt lại"
                )));
            }
            let (copy, new) = keep_copy(path, if good { "edited" } else { "broken" }, &there)?;
            replaced = new.then_some(copy);
        }
    }
    let tmp = path.with_extension("json.tmp");
    let write = || -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(json.as_bytes())?;
        // Else a power cut can leave a file that is only zeros.
        file.sync_all()
    };
    // Before it lies there: `rules::net` may look at this very moment.
    let last = LAST_SAVE.lock().unwrap_or_else(|p| p.into_inner()).replace((path.to_path_buf(), std::time::Instant::now(), json.clone()));
    if let Err(e) = write().and_then(|_| move_over(&tmp, path)) {
        *LAST_SAVE.lock().unwrap_or_else(|p| p.into_inner()) = last;
        let _ = fs::remove_file(&tmp);
        // Most programs open a file so that others may read it, but not replace
        // it: Windows calls that "access denied", too.
        let why = if e.kind() == std::io::ErrorKind::PermissionDenied {
            say!("another program probably has it open (close it there), or it is read-only. Then make the change again", "có thể một chương trình khác đang mở tệp này (hãy đóng tệp ở đó), hoặc tệp đang bị đặt chỉ đọc. Sau đó đổi lại cài đặt một lần nữa")
        } else {
            text_file::explain_to_user(&e)
        };
        return Err(std::io::Error::new(e.kind(), say!("config.json could not be replaced: {why}", "không ghi đè được config.json: {why}")));
    }
    keep_good(path, json.as_bytes());
    basis.insert(path.to_path_buf(), Basis::Text(json.into_bytes()));
    Ok(replaced)
}

pub(crate) fn move_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            // An antivirus or a backup holds the file for a moment.
            Err(_) if tries < 8 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            done => return done,
        }
    }
}

static LAST_SAVE: Mutex<Option<(PathBuf, std::time::Instant, String)>> = Mutex::new(None);

/// What PUNI itself wrote into config.json last, if it did so since `t`: a
/// change that is not among it was the work of a command (`rules::net`).
pub(crate) fn saved_since(t: std::time::Instant) -> Option<String> {
    let last = LAST_SAVE.lock().unwrap_or_else(|p| p.into_inner());
    last.as_ref().filter(|(path, at, _)| *at > t && *path == config_path()).map(|(_, _, json)| json.clone())
}

pub use crate::registry::{find_provider_spec, ProviderSpec, PROVIDER_SPECS};

pub fn mask_secret_hint(secret: Option<&str>) -> Option<String> {
    let s = secret?.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars().count() <= 8 {
        return Some("••••".to_string());
    }
    let start: String = s.chars().take(4).collect();
    let end: String = s.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    Some(format!("{start}••••{end}"))
}

#[derive(Debug, Clone)]
pub struct ResolvedModelRuntime {
    pub preset_name: String,
    /// The combo this model was picked from, "" for none ([`combo_models`]).
    pub combo: String,
    pub provider_name: String,
    /// Provider family: "openai_compat" | "anthropic" | "azure_openai" | "bedrock"
    /// | "github_copilot" | "openai_codex" | "xai_grok".
    pub backend: String,
    /// Wire format: "chat_completions" | "responses" | "anthropic_messages" | "bedrock_converse".
    pub api: String,
    /// Chat Completions may be tried when the Responses API fails.
    pub chat_fallback: bool,
    pub model: String,
    pub api_key: String,
    /// Empty while nobody has said where the provider is ([`no_address`]).
    pub api_base: String,
    pub max_tokens: u32,
    pub context_window_tokens: u32,
    pub temperature: f64,
    pub reasoning_effort: Option<String>,
    /// The preset's own thinking level: what "Auto" gives in a chat, and what a
    /// level of the chat that the model refuses falls back to.
    pub preset_effort: Option<String>,
    /// `reasoning_effort` is the chat's own choice ([`crate::effort`]), not the preset's.
    pub chat_effort: bool,
    pub extra_headers: HashMap<String, String>,
    pub extra_query: HashMap<String, String>,
    pub extra_body: Option<Value>,
    pub thinking_style: String,
    /// Proxy URL for this provider (`network.proxy` when `useProxy` is on).
    pub proxy: Option<String>,
    /// Preset override for image input; `None` means "assume yes".
    pub supports_images: Option<bool>,
    /// Google account slot (`/u/N/`) for Gemini Web, from the provider's `authUser`.
    pub account: Option<String>,
    /// AWS region / profile (Bedrock).
    pub region: Option<String>,
    pub profile: Option<String>,
    /// The limits were not chosen by the user: see [`crate::model_limits`].
    pub window_auto: bool,
    pub output_auto: bool,
    /// Offer the tools (the history refers to them) but forbid calling one.
    pub no_tool_calls: bool,
    /// Everything was said already: an empty reply is an end, not a failure.
    pub may_be_silent: bool,
    /// Steers requests of one chat to the same prompt cache (OpenAI). Says nothing about the chat.
    pub cache_key: String,
    /// A call behind the scenes (a title, a check, a summary): it is never
    /// given more room or more effort when its answer comes back empty or cut,
    /// and is continued at most once (`runner::call_model`).
    pub background: bool,
}

fn has_text(v: Option<&str>) -> bool {
    v.is_some_and(|s| !s.trim().is_empty())
}

/// Whether it is known where a provider is: `base`, the address the settings
/// give it, or the registry's. Named endpoints, Custom, Azure OpenAI and vLLM
/// are wherever the owner says, and until then nothing is sent, least of all
/// their key. (Bedrock makes its address from the region.)
pub fn has_address(spec: Option<&ProviderSpec>, base: Option<&str>) -> bool {
    has_text(base) || spec.is_some_and(|s| !s.default_api_base.is_empty() || s.backend == "bedrock")
}

/// What the owner reads instead of an answer while the address is missing, or an
/// environment variable the settings speak of ([`unset_env`]). Up to 0.7.2 the
/// requests (and the key) went to OpenAI without an address, which is right for a
/// key of OpenAI only: whoever had set one up like that is told what to enter.
pub fn no_address(rt: &ResolvedModelRuntime) -> Option<String> {
    let known = !rt.api_base.trim().is_empty() || rt.backend == "bedrock";
    let (provider, model) = (provider_label(&rt.provider_name), rt.model.trim());
    let maps = rt.extra_headers.values().chain(rt.extra_query.values());
    let values = [&rt.api_key].into_iter().chain(&rt.region).chain(&rt.profile).chain(maps);
    if let Some(why) = unset_env(&provider, &rt.api_base, values) {
        return Some(why);
    }
    // An endpoint of the owner's without a key either: mostly one that was
    // removed while a model of it stayed (up to 0.7.2 Settings left them behind).
    if !known && rt.api_key.is_empty() && !model.is_empty() && find_provider_spec(&rt.provider_name).is_none() {
        return Some(say!(
            "Nothing was sent: the model {model} belongs to {provider}, which is gone from PUNI or has no address yet. Pick another model (the button under the message field, or /model), or enter the address of {provider} in Settings → Providers (add it again if it is gone). The model can be removed there as well, at the top of the page.",
            "Chưa gửi gì đi: model {model} thuộc {provider}, mà {provider} không còn trong PUNI hoặc chưa có địa chỉ. Hãy chọn model khác (nút model dưới ô chat, hoặc lệnh /model), hoặc nhập địa chỉ của {provider} trong Cài đặt → Nhà cung cấp (thêm lại nếu nó không còn). Model này cũng gỡ được ở đó, ngay đầu trang."
        ));
    }
    (!known).then(|| {
        say!(
            "Enter the address first: it is not known where {provider} is, so nothing was sent (Settings → Providers). If its API key comes from OpenAI, the address is https://api.openai.com/v1. Up to PUNI 0.7.2 an empty field meant that.",
            "Nhập địa chỉ trước: chưa biết {provider} ở đâu nên chưa gửi gì đi (Cài đặt → Nhà cung cấp). Nếu API key là của OpenAI thì địa chỉ là https://api.openai.com/v1. Đến bản PUNI 0.7.2, ô trống được hiểu là địa chỉ này."
        )
    })
}

/// Why a chat cannot be answered before anything is sent: no model is left (the
/// owner has removed the last one, [`remove_model`]), or what [`no_address`] says.
/// (That alone is asked for the list of a provider's models, which needs none.)
pub fn cannot_ask(rt: &ResolvedModelRuntime) -> Option<String> {
    if rt.model.trim().is_empty() {
        return Some(say!(
            "Nothing was sent: no model is chosen. Pick one with the button under the message field, or add one in Settings → Providers.",
            "Chưa gửi gì đi: chưa có model nào được chọn. Hãy chọn một model bằng nút model dưới ô chat, hoặc thêm model trong Cài đặt → Nhà cung cấp."
        ));
    }
    no_address(rt)
}

/// The providers that have a key and lack only their address.
pub fn without_address(cfg: &Config) -> Vec<String> {
    let lacks = |(name, p): &(&String, &ProviderConfig)| has_text(p.api_key.as_deref()) && !has_address(find_provider_spec(name), p.api_base.as_deref());
    cfg.providers.iter().filter(lacks).map(|(name, _)| name.clone()).collect()
}

/// The provider's key in the environment. `base` is the address the settings
/// give it: without any the key has nowhere to go ([`has_address`]).
pub fn key_in_env(spec: &ProviderSpec, base: Option<&str>) -> Option<String> {
    if spec.env_key.is_empty() || !has_address(Some(spec), base) {
        return None;
    }
    std::env::var(spec.env_key).ok().filter(|v| !v.trim().is_empty())
}

fn provider_key(cfg: &Config, spec: &ProviderSpec) -> bool {
    let p = cfg.providers.get(spec.name);
    let base = p.and_then(|p| p.api_base.as_deref());
    has_text(p.and_then(|p| p.api_key.as_deref())) && has_address(Some(spec), base) || key_in_env(spec, base).is_some()
}

/// Config entries that are not registry providers (named OpenAI-compatible endpoints).
fn custom_provider<'a>(cfg: &'a Config, name: &str) -> Option<&'a String> {
    let norm = crate::registry::normalize_name(name);
    cfg.providers.keys().find(|k| crate::registry::normalize_name(k) == norm && find_provider_spec(k).is_none())
}

/// Picks the provider for a model, like nanobot's `Config._match_provider`. What
/// the user has entered goes before a key that is only in the environment: that
/// may be there for something else, and the chat would go to another company.
pub fn resolve_provider_name(cfg: &Config, explicit_provider: &str, model: &str) -> String {
    let exp = crate::registry::normalize_name(explicit_provider);
    if !exp.is_empty() && exp != "auto" {
        if let Some(name) = custom_provider(cfg, &exp) {
            return name.clone();
        }
        return exp;
    }
    let model_lc = model.to_lowercase();
    let model_norm = model_lc.replace('-', "_");
    let prefix = model_lc.split_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
    let norm_prefix = prefix.replace('-', "_");
    let prefixed = if prefix.is_empty() { None } else { find_provider_spec(&prefix) };
    let base_of = |name: &str| cfg.providers.get(name).and_then(|p| p.api_base.as_deref()).filter(|b| !b.trim().is_empty());
    let entered = |s: &ProviderSpec| has_text(cfg.providers.get(s.name).and_then(|p| p.api_key.as_deref()));

    // An explicit "provider/" prefix wins.
    if let Some(spec) = PROVIDER_SPECS.iter().find(|s| !s.transcription_only && !prefix.is_empty() && s.name == norm_prefix) {
        if spec.is_oauth || spec.is_local || spec.is_direct || provider_key(cfg, spec) {
            return spec.name.to_string();
        }
    }
    if !prefix.is_empty() {
        if let Some(name) = custom_provider(cfg, &norm_prefix) {
            return name.clone();
        }
    }
    let mut hits: Vec<&ProviderSpec> = Vec::new();
    for spec in PROVIDER_SPECS.iter().filter(|s| !s.transcription_only) {
        let hit = spec.keywords.iter().any(|kw| model_lc.contains(kw) || model_norm.contains(&kw.replace('-', "_")));
        if !hit {
            continue;
        }
        if spec.is_local {
            // Local providers only take keyword matches once their endpoint is set.
            if base_of(spec.name).is_none() || prefixed.is_some_and(|p| p.name != spec.name) {
                continue;
            }
        }
        if spec.is_oauth || spec.is_local || provider_key(cfg, spec) || (spec.is_direct && cfg.providers.contains_key(spec.name)) {
            hits.push(spec);
        }
    }
    if let Some(first) = hits.first() {
        // (A keyword may be there by chance: "ark" of VolcEngine in "spark".)
        let only_in_env = !(first.is_oauth || first.is_local || first.is_direct || entered(first));
        let own = hits.iter().find(|s| entered(s)).or_else(|| hits.iter().find(|s| base_of(s.name).is_some()));
        return own.filter(|_| only_in_env).unwrap_or(first).name.to_string();
    }
    // A configured local endpoint serves models without known keywords.
    if prefixed.is_none() {
        let locals: Vec<_> = PROVIDER_SPECS.iter().filter(|s| s.is_local && base_of(s.name).is_some()).collect();
        if let Some(s) = locals.iter().find(|s| !s.base_keyword.is_empty() && base_of(s.name).is_some_and(|b| b.contains(s.base_keyword))) {
            return s.name.to_string();
        }
        if let Some(s) = locals.first() {
            return s.name.to_string();
        }
    }
    // Key prefix on configured keys (e.g. "sk-or-" is OpenRouter).
    for spec in PROVIDER_SPECS.iter().filter(|s| !s.key_prefix.is_empty()) {
        if cfg.providers.get(spec.name).and_then(|p| p.api_key.as_deref()).is_some_and(|k| fill_env(k).trim().starts_with(spec.key_prefix)) {
            return spec.name.to_string();
        }
    }
    // OAuth providers are never fallbacks: they need an explicit model choice.
    let with_key = |ok: &dyn Fn(&ProviderSpec) -> bool| PROVIDER_SPECS.iter().find(|s| !s.is_oauth && !s.transcription_only && ok(s) && provider_key(cfg, s));
    if let Some(spec) = with_key(&entered).or_else(|| with_key(&|s| base_of(s.name).is_some())) {
        return spec.name.to_string();
    }
    if let Some((name, _)) = cfg.providers.iter().find(|(n, p)| find_provider_spec(n).is_none() && has_text(p.api_base.as_deref())) {
        return name.clone();
    }
    if has_text(base_of("custom")) {
        return "custom".to_string();
    }
    // Of one that lacks only its address the owner hears that ([`no_address`]).
    without_address(cfg).into_iter().next().unwrap_or_else(|| with_key(&|_| true).map_or("openai", |s| s.name).to_string())
}

/// Expands `${VAR}` references (used in proxy URLs).
pub(crate) fn expand_env(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        match rest[i + 2..].find('}') {
            Some(j) => {
                out.push_str(&std::env::var(&rest[i + 2..i + 2 + j]).unwrap_or_default());
                rest = &rest[i + 3 + j..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// `text` of a provider's settings with every `${NAME}` in it filled in from the
/// environment: that is how nanobot's documentation has keys written down. Done
/// when a request is made, so the value itself is never stored. A variable that
/// is not set stays as it is written ([`unset_env`] tells the owner).
pub(crate) fn fill_env(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((at, name)) = env_ref(rest) {
        let end = at + "${}".len() + name.len();
        out.push_str(&rest[..at]);
        match std::env::var(name) {
            Ok(value) if !value.trim().is_empty() => out.push_str(value.trim()),
            _ => out.push_str(&rest[at..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The first `${NAME}` in a text: where it begins, and the name.
fn env_ref(text: &str) -> Option<(usize, &str)> {
    text.match_indices("${").find_map(|(at, _)| {
        let (name, _) = text[at + 2..].split_once('}')?;
        let good = !name.starts_with(|c: char| c.is_ascii_digit()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        (good && !name.is_empty()).then_some((at, name))
    })
}

/// [`fill_env`] for all texts in a value.
pub(crate) fn fill_env_in(v: &mut Value) {
    match v {
        Value::String(s) => *s = fill_env(s),
        Value::Array(a) => a.iter_mut().for_each(fill_env_in),
        Value::Object(m) => m.values_mut().for_each(fill_env_in),
        _ => {}
    }
}

/// What the owner reads when a request to `provider` needs a variable that is not
/// set: one anywhere in its address `base`, or one that is the whole of another of
/// its `values` (a key, a header …), also behind "Bearer ". A key may well have
/// `${ab}` somewhere in the middle and mean just that, as may a text for the model
/// in `extra_body`: they go out as they are written.
pub(crate) fn unset_env<'a>(provider: &str, base: &'a str, values: impl IntoIterator<Item = &'a String>) -> Option<String> {
    let variable = unset_name(base, values)?;
    Some(say!(
        "Nothing was sent: the settings of {provider} take a value from the environment variable {variable}, which is not set. Set it and start PUNI again, or enter the value itself in Settings → Providers.",
        "Chưa gửi gì đi: cài đặt của {provider} lấy giá trị từ biến môi trường {variable}, mà biến này chưa có. Hãy đặt biến đó rồi mở lại PUNI, hoặc nhập thẳng giá trị trong Cài đặt → Nhà cung cấp."
    ))
}

/// The variable of [`unset_env`] alone, for what is no provider of models (web search).
pub(crate) fn unset_name<'a>(base: &'a str, values: impl IntoIterator<Item = &'a String>) -> Option<&'a str> {
    let whole = |value: &'a String| {
        let v = value.trim();
        let v = v.get(..7).filter(|b| b.eq_ignore_ascii_case("bearer ")).map_or(v, |b| v[b.len()..].trim_start());
        env_ref(v).filter(|(at, name)| *at == 0 && "${}".len() + name.len() == v.len())
    };
    env_ref(base).or_else(|| values.into_iter().find_map(whole)).map(|(_, name)| name)
}

/// The global proxy URL (`network.proxy`), normalized; `None` when unset.
pub fn network_proxy(cfg: &Config) -> Option<String> {
    let raw = expand_env(cfg.network.proxy.as_deref().unwrap_or("").trim());
    if raw.trim().is_empty() {
        return None;
    }
    Some(if raw.contains("://") { raw } else { format!("http://{raw}") })
}

/// The Gemini Web provider's runtime (cookie, account slot, base, proxy),
/// whatever model the agent uses; for the local API server.
pub fn gemini_web_runtime(cfg: &Config) -> ResolvedModelRuntime {
    let pcfg = cfg.providers.get("gemini_web").cloned().unwrap_or_default();
    let text = |v: &Option<String>| v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(fill_env);
    ResolvedModelRuntime {
        preset_name: "gemini_api".into(),
        provider_name: "gemini_web".into(),
        backend: "gemini_web".into(),
        api: "gemini_web".into(),
        chat_fallback: false,
        model: String::new(),
        api_key: text(&pcfg.api_key).unwrap_or_default(),
        api_base: text(&pcfg.api_base).unwrap_or_else(|| "https://gemini.google.com".into()),
        max_tokens: 0,
        context_window_tokens: 0,
        temperature: 1.0,
        reasoning_effort: None,
        preset_effort: None,
        chat_effort: false,
        combo: String::new(),
        extra_headers: HashMap::new(),
        extra_query: HashMap::new(),
        extra_body: None,
        thinking_style: String::new(),
        proxy: if pcfg.use_proxy { network_proxy(cfg) } else { None },
        supports_images: None,
        account: pcfg.extra.get("authUser").and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string()))).filter(|s| !s.trim().is_empty()),
        region: None,
        profile: None,
        window_auto: false,
        output_auto: false,
        no_tool_calls: false,
        may_be_silent: false,
        cache_key: String::new(),
        background: false,
    }
}

pub fn resolve_model_runtime(cfg: &Config, preset_override: Option<&str>) -> ResolvedModelRuntime {
    resolve_model_runtime_with(cfg, preset_override, None)
}

/// The runtime of a preset with `effort` as its thinking level instead of the
/// preset's own (`None` keeps that). Set before anything else is decided: the
/// level picks the API of some providers (OpenAI's reasoning goes to the
/// Responses API) and the automatic output limit. Use [`resolve_for_chat`]
/// for a chat's choice, which fits it to the model first.
pub fn resolve_model_runtime_with(cfg: &Config, preset_override: Option<&str>, effort: Option<&str>) -> ResolvedModelRuntime {
    let defaults = &cfg.agents.defaults;
    // (Of a combo the first of its models; one whose models are all gone is as good as removed.)
    let named = |name: Option<&str>| {
        let (name, p) = name.map(str::trim).filter(|s| !s.is_empty()).and_then(|name| defaults.model_presets.get_key_value(name))?;
        if p.combo.is_empty() {
            return Some((name, p, ""));
        }
        let (first, p) = defaults.model_presets.get_key_value(combo_models(cfg, name).first()?)?;
        Some((first, p, name.as_str()))
    };
    // A chat whose model was removed goes on with the main one.
    let chosen = named(preset_override).or_else(|| named(defaults.model_preset.as_deref()));
    let combo = chosen.map(|(.., combo)| combo.to_string()).unwrap_or_default();
    let (preset_name, mut p) = match chosen {
        Some((name, p, _)) => (name.to_string(), p.clone()),
        None => (
            "default".to_string(),
            ModelPresetConfig {
                model: defaults.model.clone(),
                provider: defaults.provider.clone(),
                max_tokens: defaults.max_tokens,
                context_window_tokens: defaults.context_window_tokens,
                temperature: defaults.temperature,
                reasoning_effort: defaults.reasoning_effort.clone(),
                supports_images: None,
                api: None,
                extra_headers: None,
                extra_query: None,
                extra_body: None,
                combo: Vec::new(),
                extra: Default::default(),
            },
        ),
    };
    let preset_effort = p.reasoning_effort.clone().filter(|e| !e.trim().is_empty());
    let chat_effort = effort.map(str::trim).filter(|e| !e.is_empty());
    if let Some(e) = chat_effort {
        p.reasoning_effort = Some(e.to_string());
    }

    let provider_name = resolve_provider_name(cfg, &p.provider, &p.model);
    let spec = find_provider_spec(&provider_name);
    let pcfg = cfg.providers.get(&provider_name).cloned().unwrap_or_default();

    let api_key = pcfg
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fill_env)
        .or_else(|| spec.and_then(|s| key_in_env(s, pcfg.api_base.as_deref())))
        .unwrap_or_default();

    let configured_base = pcfg.api_base.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(fill_env);
    // Never the address of another company in place of a missing one: that is
    // where the key and the chat would go.
    let api_base = configured_base.clone().or_else(|| spec.map(|s| s.default_api_base.to_string())).unwrap_or_default();

    let wire_model = match spec {
        Some(sp) => sp.request_model_name(&p.model),
        // Named custom providers own their own "name/" prefix.
        None => match p.model.split_once('/') {
            Some((pre, rest)) if crate::registry::normalize_name(pre) == crate::registry::normalize_name(&provider_name) => rest.to_string(),
            _ => p.model.clone(),
        },
    };

    let backend = spec.map(|s| s.backend).unwrap_or("openai_compat").to_string();
    let api_cfg = p.api.as_ref().or(pcfg.api.as_ref());
    let preferred = api_cfg.and_then(|a| a.preferred_api.clone()).filter(|a| !a.trim().is_empty());
    let effort = p.reasoning_effort.as_deref().filter(|e| !e.trim().is_empty());
    let caps = spec.and_then(|s| s.responses);
    let (api, chat_fallback) = match (preferred, backend.as_str()) {
        (Some(a), _) => {
            let allows = api_cfg.is_some_and(|a| a.supported_apis.iter().any(|x| x == "chat_completions"));
            (a, allows)
        }
        (None, "anthropic") => ("anthropic_messages".to_string(), false),
        (None, "bedrock") => ("bedrock_converse".to_string(), false),
        (None, "gemini_web") => ("gemini_web".to_string(), false),
        (None, "azure_openai" | "openai_codex" | "xai_grok" | "chatgpt") => ("responses".to_string(), false),
        (None, _) => match caps {
            Some(c)
                if c.prefers_responses(
                    &wire_model,
                    effort,
                    configured_base.as_deref().unwrap_or(""),
                    spec.map(|s| s.default_api_base).unwrap_or(""),
                ) =>
            {
                ("responses".to_string(), c.allows_chat_fallback)
            }
            _ => ("chat_completions".to_string(), false),
        },
    };

    let mut headers: HashMap<String, String> =
        spec.map(|s| s.default_headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()).unwrap_or_default();
    headers.extend(pcfg.extra_headers.clone().unwrap_or_default());
    headers.extend(p.extra_headers.clone().unwrap_or_default());
    let mut query = pcfg.extra_query.clone().unwrap_or_default();
    query.extend(p.extra_query.clone().unwrap_or_default());
    headers.values_mut().chain(query.values_mut()).for_each(|v| *v = fill_env(v));

    let mut temperature = p.temperature;
    if let Some(sp) = spec {
        let lc = wire_model.to_lowercase();
        if let Some((_, t)) = sp.temperature_overrides.iter().find(|(pat, _)| lc.contains(pat)) {
            temperature = *t;
        }
    }

    let mut extra_body = match (pcfg.extra_body.clone(), p.extra_body.clone()) {
        (Some(mut a), Some(b)) => {
            deep_merge(&mut a, b);
            Some(a)
        }
        (a, b) => b.or(a),
    };
    extra_body.iter_mut().for_each(fill_env_in);

    let mut rt = ResolvedModelRuntime {
        preset_name,
        combo,
        thinking_style: pcfg
            .thinking_style
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| spec.map(|s| s.thinking_style.to_string()))
            .unwrap_or_default(),
        provider_name,
        backend,
        api,
        chat_fallback,
        model: wire_model,
        api_key,
        api_base,
        max_tokens: p.max_tokens,
        context_window_tokens: p.context_window_tokens,
        temperature,
        reasoning_effort: p.reasoning_effort.clone().filter(|e| !e.trim().is_empty()),
        preset_effort,
        chat_effort: chat_effort.is_some(),
        extra_headers: headers,
        extra_query: query,
        extra_body,
        proxy: if pcfg.use_proxy { network_proxy(cfg) } else { None },
        supports_images: p.supports_images,
        account: pcfg.extra.get("authUser").and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_i64().map(|n| n.to_string()))).filter(|s| !s.trim().is_empty()),
        region: pcfg.region.as_deref().map(fill_env),
        profile: pcfg.profile.as_deref().map(fill_env),
        window_auto: false,
        output_auto: false,
        no_tool_calls: false,
        may_be_silent: false,
        cache_key: String::new(),
        background: false,
    };
    crate::model_limits::apply(&mut rt);
    rt
}

/// The runtime of a preset in a chat that chose its own thinking level
/// (`chat_effort`, see [`crate::effort`]; `None` is Auto). The choice is
/// fitted to the levels the model takes; a model that takes none, or the
/// preset's own level, leaves the preset as it is.
pub fn resolve_for_chat(cfg: &Config, preset: Option<&str>, chat_effort: Option<&str>) -> ResolvedModelRuntime {
    let base = resolve_model_runtime(cfg, preset);
    match chat_effort.and_then(|e| crate::effort::fit(e, &crate::providers::effort_levels(&base))) {
        Some(e) if base.reasoning_effort.as_deref().map(str::to_lowercase).as_deref() != Some(e) => resolve_model_runtime_with(cfg, preset, Some(e)),
        _ => base,
    }
}

/// Output tokens a helper call may use on the chat's own model.
const UTILITY_TOKENS: u32 = 1_500;

/// The model for small helper calls (a chat's title, what to remember from
/// it): the preset named in `utilityModel`, else the chat's own model, told to
/// think little and to answer briefly.
pub fn utility_runtime(cfg: &Config, session_preset: Option<&str>) -> ResolvedModelRuntime {
    let name = cfg.agents.defaults.utility_model.trim();
    let rt = if cfg.agents.defaults.model_presets.contains_key(name) { resolve_model_runtime(cfg, Some(name)) } else { resolve_model_runtime(cfg, session_preset) };
    background_runtime(&rt, UTILITY_TOKENS)
}

/// `rt` for a call behind the scenes: at most `max_tokens` of answer, and as
/// little thinking as the model allows. Thinking models that are only told
/// "low" (DeepSeek) still think for thousands of tokens, so they are told to
/// stop thinking: "none" turns it off where a switch is known
/// (`providers::apply_chat_reasoning`). OpenAI's reasoning models cannot go
/// below "low" on every version, so they get that.
pub fn background_runtime(rt: &ResolvedModelRuntime, max_tokens: u32) -> ResolvedModelRuntime {
    let mut rt = rt.clone();
    rt.background = true;
    // The level below is not the chat's choice any more.
    rt.chat_effort = false;
    rt.max_tokens = if rt.max_tokens == 0 { max_tokens } else { rt.max_tokens.min(max_tokens) };
    let slug = crate::registry::model_slug(&rt.model);
    let openai_reasoner = ["gpt-5", "gpt-6", "gpt-oss", "o1", "o3", "o4"].iter().any(|p| slug.starts_with(p)) && !slug.contains("chat");
    let switch = crate::providers::thinking_switch(&rt);
    rt.reasoning_effort = match rt.reasoning_effort.take().map(|e| e.to_lowercase()) {
        Some(e) if matches!(e.as_str(), "none" | "minimal" | "minimum") => Some(e),
        _ if openai_reasoner => Some("low".into()),
        // Off where the wire has a switch for it (DeepSeek thinks unless told).
        _ if switch => Some("none".into()),
        // Elsewhere "none" would be left out and mean the model's default.
        Some(_) => Some("low".into()),
        None => None,
    };
    rt
}

/// One model the user can pick: a preset, and the provider it really runs on.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    /// The preset's name (what `modelPreset`, `/model` and `spawn` use).
    pub name: String,
    /// The provider it runs on (`auto` resolved).
    pub provider: String,
    /// The model id as written in the preset.
    pub model: String,
}

impl ModelChoice {
    /// The model's own name, without a "provider/" in front.
    pub fn short(&self) -> &str {
        own_id(&self.provider, &self.model)
    }
}

/// `model` without the "provider/" somebody has put in front.
pub fn own_id<'a>(provider: &str, model: &'a str) -> &'a str {
    let m = model.trim();
    match m.split_once('/') {
        Some((pre, rest)) if crate::registry::normalize_name(pre) == crate::registry::normalize_name(provider) => rest,
        _ => m,
    }
}

/// The preset has a name the user gave it, not only one made from its model
/// id (by [`add_model`]: "gpt-5-mini", "gpt-5-mini (OpenRouter)", "… 2").
pub fn preset_has_own_name(name: &str, model: &str) -> bool {
    let model = model.trim();
    let last = model.rsplit('/').next().unwrap_or(model);
    let made = |n: &str| {
        n == model || n == last || n.strip_prefix(last).is_some_and(|rest| rest.starts_with(" (") || rest.trim().chars().all(|c| c.is_ascii_digit()))
    };
    !made(name.trim())
}

/// The name of a provider for people: the registry's label, or the name of a custom endpoint.
pub fn provider_label(name: &str) -> String {
    find_provider_spec(name).map(|s| s.label.to_string()).unwrap_or_else(|| if name == COMBO { "Combo".into() } else { name.to_string() })
}

/// A server on this PC that is asked where it always is (Ollama, LM Studio …) and
/// that a model was chosen for. There is nothing to enter for it, so only the
/// model tells that the owner has one: else it would stand among what is set up
/// for everybody.
pub fn local_in_use(cfg: &Config, spec: &ProviderSpec) -> bool {
    let d = &cfg.agents.defaults;
    // (nanobot's main model is only there, before it has a preset here.)
    let main = || crate::registry::normalize_name(&d.provider) == spec.name && !d.model.trim().is_empty();
    spec.is_local && has_address(Some(spec), None) && (main() || !models_of(cfg, spec.name).is_empty())
}

/// The provider can be called: a key or address is set (in the config or the
/// environment), it needs none ([`local_in_use`]), or it is signed in. A key alone
/// is not enough where the address is the owner's to give ([`has_address`]).
pub fn provider_ready(cfg: &Config, name: &str) -> bool {
    let spec = find_provider_spec(name);
    if let Some(p) = cfg.providers.get(name).filter(|p| has_text(p.api_key.as_deref()) || has_text(p.api_base.as_deref())) {
        return has_address(spec, p.api_base.as_deref());
    }
    match spec {
        Some(s) if s.is_oauth => crate::oauth::signed_in(name),
        // An address in the settings has counted above.
        Some(s) => key_in_env(s, None).is_some() || local_in_use(cfg, s),
        None => name == COMBO,
    }
}

/// The models of the combo `name` that are there, in their order. Empty: it is none.
pub fn combo_models(cfg: &Config, name: &str) -> Vec<String> {
    let presets = &cfg.agents.defaults.model_presets;
    let mut out: Vec<String> = Vec::new();
    for m in presets.get(name.trim()).into_iter().flat_map(|p| &p.combo) {
        if presets.get(m).is_some_and(|p| p.combo.is_empty() && !p.model.trim().is_empty()) && !out.contains(m) {
            out.push(m.clone());
        }
    }
    out
}

/// `rt`, and behind it the other models of the combo it was picked from.
pub fn stand_ins(cfg: &Config, rt: &ResolvedModelRuntime) -> Vec<ResolvedModelRuntime> {
    let others = combo_models(cfg, &rt.combo).into_iter().filter(|name| *name != rt.preset_name);
    let others = others.map(|name| ResolvedModelRuntime { combo: rt.combo.clone(), ..resolve_model_runtime(cfg, Some(&name)) });
    std::iter::once(rt.clone()).chain(others).collect()
}

/// Makes a combo of `models` and returns its name: `wanted`, or "Combo 1" when that is
/// empty, with a number behind it while it is taken. `None`: no such model is there.
pub fn add_combo(cfg: &mut Config, wanted: &str, models: &[String]) -> Option<String> {
    let presets = &mut cfg.agents.defaults.model_presets;
    let there = |m: &&String| presets.get(*m).is_some_and(|p| p.combo.is_empty());
    let combo: Vec<String> = models.iter().filter(there).cloned().collect();
    if combo.is_empty() {
        return None;
    }
    let wanted = wanted.trim().replace('/', "-");
    let taken = |n: &str| n == "default" || presets.contains_key(n);
    let name = match wanted.as_str() {
        "" => (1..).map(|n| format!("Combo {n}")).find(|n| !taken(n)),
        w if !taken(w) => Some(w.to_string()),
        w => (2..).map(|n| format!("{w} {n}")).find(|n| !taken(n)),
    }?;
    presets.insert(name.clone(), ModelPresetConfig { model: String::new(), provider: COMBO.into(), combo, ..Default::default() });
    Some(name)
}

/// Every combo and every preset with its provider: the combos first, then by provider
/// and name.
pub fn model_choices(cfg: &Config) -> Vec<ModelChoice> {
    let mut out: Vec<ModelChoice> = cfg
        .agents
        .defaults
        .model_presets
        .iter()
        .filter(|(name, p)| !p.model.trim().is_empty() || !combo_models(cfg, name).is_empty())
        .map(|(name, p)| match p.combo.is_empty() {
            true => ModelChoice { name: name.clone(), provider: resolve_provider_name(cfg, &p.provider, &p.model), model: p.model.trim().to_string() },
            false => ModelChoice { name: name.clone(), provider: COMBO.into(), model: name.clone() },
        })
        .collect();
    out.sort_by(|a, b| (b.provider == COMBO).cmp(&(a.provider == COMBO)).then_with(|| provider_label(&a.provider).to_lowercase().cmp(&provider_label(&b.provider).to_lowercase())).then_with(|| a.short().to_lowercase().cmp(&b.short().to_lowercase())));
    out
}

/// Finds a preset by its name, its model id or "provider/model", ignoring case.
pub fn find_model_choice(cfg: &Config, wanted: &str) -> Option<ModelChoice> {
    let w = wanted.trim().to_lowercase();
    if w.is_empty() {
        return None;
    }
    let all = model_choices(cfg);
    all.iter()
        .find(|c| c.name.to_lowercase() == w)
        .or_else(|| all.iter().find(|c| c.model.to_lowercase() == w || c.short().to_lowercase() == w))
        .or_else(|| all.iter().find(|c| format!("{}/{}", c.provider, c.short()).to_lowercase() == w))
        .cloned()
}

/// The preset every chat runs on unless it picked another one.
pub fn main_model(cfg: &Config) -> Option<String> {
    let d = &cfg.agents.defaults;
    d.model_preset.clone().filter(|n| d.model_presets.contains_key(n))
}

/// Makes a preset the main model: `modelPreset`, and its model, provider and
/// limits copied to `agents.defaults` too (for what reads only those, nanobot
/// among them). `false` when there is no such preset.
pub fn set_main_model(cfg: &mut Config, name: &str) -> bool {
    // (Of a combo the first model.)
    let first = combo_models(cfg, name).into_iter().next();
    let d = &mut cfg.agents.defaults;
    let Some(p) = d.model_presets.get(first.as_deref().unwrap_or(name)).filter(|p| p.combo.is_empty()).cloned() else { return false };
    d.model_preset = Some(name.to_string());
    d.model = p.model;
    d.provider = p.provider;
    d.max_tokens = p.max_tokens;
    d.context_window_tokens = p.context_window_tokens;
    d.temperature = p.temperature;
    d.reasoning_effort = p.reasoning_effort;
    true
}

/// Adds `model` of `provider` as a preset with the usual settings and returns
/// its name; one that is there already is only returned. The name is the
/// model id, or "model (provider)" when another provider has that id.
pub fn add_model(cfg: &mut Config, provider: &str, model: &str) -> String {
    let model = model.trim();
    if let Some(c) = model_choices(cfg).into_iter().find(|c| c.provider == provider && (c.model == model || c.short() == model)) {
        return c.name;
    }
    let presets = &mut cfg.agents.defaults.model_presets;
    let short = model.rsplit('/').next().unwrap_or(model).to_string();
    let mut name = if short.is_empty() { model.to_string() } else { short };
    if presets.contains_key(&name) || name == "default" {
        name = format!("{name} ({})", provider_label(provider));
    }
    let mut n = 2;
    while presets.contains_key(&name) {
        name = format!("{} {n}", name.trim_end_matches(|c: char| c.is_ascii_digit()).trim_end());
        n += 1;
    }
    // `kaiz/deepseek-ai/x` of an API that is called kaiz: the name in front is taken off
    // when a request is made, and here it belongs to the id.
    let model = if find_provider_spec(provider).is_none() && own_id(provider, model) != model { format!("{provider}/{model}") } else { model.to_string() };
    presets.insert(name.clone(), ModelPresetConfig { model, provider: provider.to_string(), supports_images: None, ..Default::default() });
    name
}

/// Removes a preset and every mention of it. The main model moves to another
/// preset when it was this one; after the last one there is none.
pub fn remove_model(cfg: &mut Config, name: &str) {
    // A combo is only taken apart: who was on it goes on with its first model.
    let first = combo_models(cfg, name).into_iter().next();
    let d = &mut cfg.agents.defaults;
    d.model_presets.remove(name);
    // A combo goes on with the others; one without any goes too.
    let mut empty = Vec::new();
    for (combo, p) in d.model_presets.iter_mut().filter(|(_, p)| p.combo.iter().any(|m| m == name)) {
        p.combo.retain(|m| m != name);
        if p.combo.is_empty() {
            empty.push(combo.clone());
        }
    }
    if d.utility_model == name {
        d.utility_model.clear();
    }
    d.fallback_models.retain(|f| f.as_str() != Some(name));
    d.model_call_order.retain(|n| n != name);
    if d.model_preset.as_deref() == Some(name) {
        d.model_preset = None;
        // One that answers goes before one whose provider is not set up.
        let all: Vec<ModelChoice> = model_choices(cfg).into_iter().filter(|c| c.provider != COMBO).collect();
        if let Some(next) = first.or_else(|| Some(all.iter().find(|c| provider_ready(cfg, &c.provider)).or(all.first())?.name.clone())) {
            set_main_model(cfg, &next);
        } else {
            // The copy goes too: `adopt_main_model` would bring it back at the next start.
            cfg.agents.defaults.model.clear();
        }
    } else if let Some(main) = main_model(cfg).filter(|m| !combo_models(cfg, m).is_empty()) {
        // (It may have been the first one of the main combo, whose copy stands there.)
        set_main_model(cfg, &main);
    }
    empty.iter().for_each(|combo| remove_model(cfg, combo));
}

/// The models that belong to `provider`: their preset names it, or their id
/// begins with its name. (One on "auto" that only happens to run there finds
/// another provider.)
pub fn models_of(cfg: &Config, provider: &str) -> Vec<String> {
    let name = crate::registry::normalize_name(provider);
    let belongs = |p: &ModelPresetConfig| match crate::registry::normalize_name(&p.provider).as_str() {
        "" | "auto" => p.model.split_once('/').is_some_and(|(pre, _)| crate::registry::normalize_name(pre) == name),
        own => own == name,
    };
    cfg.agents.defaults.model_presets.iter().filter(|(_, p)| belongs(p)).map(|(n, _)| n.clone()).collect()
}

/// The address somebody typed or pasted for an API, as requests need it: with a
/// scheme, without the `/chat/completions` that documentation shows. `None`: none.
pub fn api_address(typed: &str) -> Option<String> {
    let t = typed.trim().trim_end_matches('/');
    let t = t.strip_suffix("/chat/completions").unwrap_or(t);
    // (`${NAME}` is filled in when a request is made.)
    if t.contains("${") {
        return Some(t.to_string());
    }
    // (A server at home is mostly asked without TLS.)
    let at_home = || reqwest::Url::parse(&format!("http://{t}")).is_ok_and(|u| u.host_str().is_some_and(|h| !h.contains('.') || h.parse::<std::net::IpAddr>().is_ok()));
    let t = if t.contains("://") { t.to_string() } else { format!("{}://{t}", if at_home() { "http" } else { "https" }) };
    let url = reqwest::Url::parse(&t).ok()?;
    let host = url.host_str().unwrap_or_default();
    let known = matches!(url.scheme(), "http" | "https") && (host.contains(['.', ':']) || host == "localhost" || url.port().is_some());
    known.then_some(t)
}

/// A name for the API at `address` that is not `taken`: `kaiz` for
/// `https://api.kaiz.vn/v1`, `kaiz_2` for another key of the same place.
pub fn name_for_api(address: &str, taken: impl Fn(&str) -> bool) -> String {
    const COMMON: &[&str] = &["api", "apis", "www", "gateway", "gw", "proxy", "llm", "ai", "openai", "chat", "v1", "com", "net", "org", "co", "edu"];
    let url = reqwest::Url::parse(address).ok();
    let host = url.as_ref().and_then(|u| u.host_str()).unwrap_or("api").to_lowercase();
    let plain = |t: &str| t.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("_");
    let name = if host == "localhost" || host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        let port = url.as_ref().and_then(|u| u.port()).map(|p| format!("_{p}")).unwrap_or_default();
        format!("{}{port}", plain(&host))
    } else {
        let mut parts: Vec<&str> = host.split('.').collect();
        parts.pop();
        parts.iter().find(|p| !COMMON.contains(*p)).map_or_else(|| plain(&host), |p| plain(p))
    };
    // (The name of one of PUNI's own providers is not free.)
    let name = if find_provider_spec(&name).is_some() || name == "auto" { plain(&host) } else { name };
    if !taken(&name) {
        return name;
    }
    (2..).map(|n| format!("{name}_{n}")).find(|n| !taken(n)).unwrap_or_default()
}

/// Removes an endpoint of the owner's with its models: left behind, they stand
/// in every list and answer nothing any more.
pub fn remove_endpoint(cfg: &mut Config, provider: &str) {
    let name = crate::registry::normalize_name(provider);
    let models = models_of(cfg, provider);
    cfg.providers.remove(provider);
    cfg.agents.defaults.fallback_models.retain(|f| f.get("provider").and_then(Value::as_str).is_none_or(|p| crate::registry::normalize_name(p) != name));
    // (The main one last, so that none of the others takes its place.)
    let main = main_model(cfg);
    let (last, first): (Vec<_>, Vec<_>) = models.into_iter().partition(|m| main.as_ref() == Some(m));
    for model in first.iter().chain(&last) {
        remove_model(cfg, model);
    }
}

/// Before models lived with their providers, the main model was only
/// `agents.defaults.model`. Such a config gets a preset for it, made the main
/// model, so that it shows with its provider and in the chat's model menu.
/// Only for a provider that can be called. `true` when something changed.
pub fn adopt_main_model(cfg: &mut Config) -> bool {
    if main_model(cfg).is_some() {
        return false;
    }
    let d = cfg.agents.defaults.clone();
    if d.model.trim().is_empty() {
        return false;
    }
    let provider = resolve_provider_name(cfg, &d.provider, &d.model);
    if !provider_ready(cfg, &provider) {
        return false;
    }
    let existing = model_choices(cfg).into_iter().find(|c| c.provider == provider && c.model == d.model.trim());
    let name = match existing {
        Some(c) => c.name,
        None => {
            let name = add_model(cfg, &provider, &d.model);
            if let Some(p) = cfg.agents.defaults.model_presets.get_mut(&name) {
                p.max_tokens = d.max_tokens;
                p.context_window_tokens = d.context_window_tokens;
                p.temperature = d.temperature;
                p.reasoning_effort = d.reasoning_effort.clone();
            }
            name
        }
    };
    set_main_model(cfg, &name)
}

/// Merges `over` into `base`: objects key by key, anything else replaces.
pub fn deep_merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(&k) {
                    Some(slot) if slot.is_object() && v.is_object() => deep_merge(slot, v),
                    _ => {
                        a.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

#[cfg(test)]
mod model_choice_tests {
    use super::*;

    fn with_key(c: &mut Config, provider: &str) {
        c.providers.insert(provider.into(), ProviderConfig { api_key: Some("sk-x".into()), ..Default::default() });
    }

    #[test]
    fn only_the_app_itself_uses_the_owners_data() {
        assert_ne!(data_dir(), dirs::home_dir().unwrap().join(".punibot"));
        assert!(is_app(Path::new("C:/x/target/debug/PUNI.exe")) && is_app(Path::new("punibot.exe")));
        for other in ["C:/x/target/debug/deps/PUNI-3f2a91c0.exe", "C:/Temp/guard-copy.exe", "C:/x/target/debug/examples/tool_lab.exe", ""] {
            assert!(!is_app(Path::new(other)), "{other}");
        }
    }

    #[test]
    fn an_old_main_model_becomes_a_preset_with_its_provider() {
        let mut c = Config::default();
        with_key(&mut c, "deepseek");
        c.agents.defaults.model = "deepseek-chat".into();
        c.agents.defaults.provider = "deepseek".into();
        c.agents.defaults.context_window_tokens = 1_000_000;
        c.agents.defaults.reasoning_effort = Some("max".into());
        assert!(adopt_main_model(&mut c));
        assert!(!adopt_main_model(&mut c), "once");
        let main = main_model(&c).unwrap();
        assert_eq!(main, "deepseek-chat");
        let p = &c.agents.defaults.model_presets[&main];
        assert_eq!((p.provider.as_str(), p.context_window_tokens, p.reasoning_effort.as_deref()), ("deepseek", 1_000_000, Some("max")));
        let rt = resolve_model_runtime(&c, None);
        assert_eq!((rt.provider_name.as_str(), rt.model.as_str(), rt.preset_name.as_str()), ("deepseek", "deepseek-chat", "deepseek-chat"));
        // A provider nobody set up is left alone.
        let mut fresh = Config::default();
        assert!(!adopt_main_model(&mut fresh));
        assert!(fresh.agents.defaults.model_presets.is_empty());
    }

    #[test]
    fn models_of_several_providers_are_picked_by_name_or_id() {
        let mut c = Config::default();
        with_key(&mut c, "openai");
        with_key(&mut c, "openrouter");
        let a = add_model(&mut c, "openai", "gpt-5-mini");
        let b = add_model(&mut c, "openrouter", "openai/gpt-5-mini");
        let again = add_model(&mut c, "openai", "gpt-5-mini");
        assert_eq!(a, "gpt-5-mini");
        assert_eq!(again, a, "the same model is not added twice");
        assert_eq!(b, "gpt-5-mini (OpenRouter)");
        let choices = model_choices(&c);
        assert_eq!(choices.iter().map(|c| c.provider.as_str()).collect::<Vec<_>>(), ["openai", "openrouter"]);
        assert_eq!(find_model_choice(&c, "GPT-5-MINI").unwrap().name, a);
        assert_eq!(find_model_choice(&c, "openrouter/openai/gpt-5-mini").unwrap().name, b);
        assert!(find_model_choice(&c, "claude").is_none());
        assert!(!preset_has_own_name(&a, "gpt-5-mini") && !preset_has_own_name(&b, "openai/gpt-5-mini"));
        assert!(!preset_has_own_name("claude-sonnet-4.5", "anthropic/claude-sonnet-4.5"));
        assert!(preset_has_own_name("fast", "gpt-5-mini"));
        assert!(set_main_model(&mut c, &b));
        assert_eq!((c.agents.defaults.model.as_str(), c.agents.defaults.provider.as_str()), ("openai/gpt-5-mini", "openrouter"));
        assert_eq!(resolve_model_runtime(&c, None).provider_name, "openrouter");
        assert_eq!(resolve_model_runtime(&c, Some(&a)).provider_name, "openai");
        // A chat that has a model which is gone runs on the main one.
        assert_eq!(resolve_model_runtime(&c, Some("gone")).preset_name, b);
        c.agents.defaults.utility_model = b.clone();
        remove_model(&mut c, &b);
        assert_eq!(main_model(&c).as_deref(), Some(a.as_str()), "the main model moves on");
        assert!(c.agents.defaults.utility_model.is_empty());
    }

    /// Ollama at its usual address: there is nothing to enter for it.
    #[test]
    fn a_server_on_this_pc_counts_once_a_model_is_chosen_for_it() {
        let ready = |c: &Config, name: &str| PROVIDER_SPECS.iter().find(|s| s.name == name).is_some_and(|s| local_in_use(c, s));
        // (OpenVINO has no key in the environment that could make it ready.)
        for name in ["ollama", "lm_studio", "atomic_chat", "ovms"] {
            let mut c = Config::default();
            assert!(!ready(&c, name), "{name}: nobody has touched it");
            let model = add_model(&mut c, name, "qwen3:8b");
            assert!(ready(&c, name) && provider_ready(&c, name), "{name}");
            set_main_model(&mut c, &model);
            let rt = resolve_model_runtime(&c, None);
            assert_eq!((rt.provider_name.as_str(), rt.api_base.as_str()), (name, find_provider_spec(name).unwrap().default_api_base));
            assert!(no_address(&rt).is_none());
            // The others are still nobody's.
            assert!(!["ollama", "lm_studio", "atomic_chat", "ovms"].iter().any(|other| *other != name && ready(&c, other)));
            // Its last model is removed: so it is again, also after the next start.
            remove_model(&mut c, &model);
            let mut c: Config = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
            assert!(!ready(&c, name) && !adopt_main_model(&mut c) && model_choices(&c).is_empty(), "{name}");
        }
        // The same for a service whose key is still there; one of two leaves the other.
        let mut c = Config::default();
        with_key(&mut c, "openai");
        let (big, small) = (add_model(&mut c, "openai", "big"), add_model(&mut c, "openai", "small"));
        set_main_model(&mut c, &big);
        remove_model(&mut c, &big);
        assert_eq!((main_model(&c), c.agents.defaults.model.as_str()), (Some(small.clone()), "small"));
        assert!(cannot_ask(&resolve_model_runtime(&c, None)).is_none());
        remove_model(&mut c, &small);
        assert!(!adopt_main_model(&mut c) && main_model(&c).is_none());
        // A chat then hears that there is no model, whatever its provider would say.
        let rt = resolve_model_runtime(&c, Some(&small));
        assert!(no_address(&rt).is_none() && cannot_ask(&rt).is_some_and(|why| why.contains("model")));
        assert!(!provider_ready(&Config::default(), "ovms"));
        // nanobot's main model, which has no preset yet: it is no longer lost.
        let mut old = Config::default();
        (old.agents.defaults.provider, old.agents.defaults.model) = ("ovms".into(), "llama3".into());
        assert!(adopt_main_model(&mut old) && main_model(&old).as_deref() == Some("llama3"));
        // Where vLLM and a cloud service are a model does not tell.
        for name in ["vllm", "groq"] {
            let mut c = Config::default();
            add_model(&mut c, name, "m");
            assert!(!ready(&c, name), "{name}");
        }
    }

    #[test]
    fn an_endpoint_goes_with_its_models() {
        let mut c = Config::default();
        c.providers.insert("my-gateway".into(), ProviderConfig { api_base: Some("http://10.0.0.5:8000/v1".into()), ..Default::default() });
        // Its name comes before those of the others, and nobody has set it up.
        let asleep = add_model(&mut c, "anthropic", "claude-x");
        let (big, small) = (add_model(&mut c, "my-gateway", "big"), add_model(&mut c, "my_gateway", "small"));
        let preset = |model: &str| ModelPresetConfig { model: model.into(), provider: "auto".into(), ..Default::default() };
        c.agents.defaults.model_presets.insert("prefixed".into(), preset("my-gateway/third"));
        // It runs there only because nothing else is set up.
        c.agents.defaults.model_presets.insert("anywhere".into(), preset("some-model"));
        with_key(&mut c, "openai");
        let kept = add_model(&mut c, "openai", "gpt-5-mini");
        set_main_model(&mut c, &big);
        c.agents.defaults.utility_model = small.clone();
        c.agents.defaults.fallback_models = vec![serde_json::json!("prefixed"), serde_json::json!({ "provider": "my_gateway", "model": "x" }), serde_json::json!({ "provider": "openai", "model": "y" })];
        assert_eq!(models_of(&c, "my-gateway"), [big.clone(), "prefixed".into(), small.clone()]);
        remove_endpoint(&mut c, "my-gateway");
        let d = &c.agents.defaults;
        assert_eq!(d.model_presets.keys().collect::<Vec<_>>(), ["anywhere", asleep.as_str(), kept.as_str()]);
        let main = main_model(&c).unwrap();
        assert!(provider_ready(&c, &resolve_model_runtime(&c, None).provider_name), "one that answers takes over: {main}");
        assert_eq!((d.utility_model.as_str(), d.fallback_models.len()), ("", 1));
        // The chat that was on it, and the settings themselves.
        assert_eq!(resolve_model_runtime(&c, Some(&big)).provider_name, "openai");
        assert!(!c.providers.contains_key("my-gateway"));
        // The last ones of all: no model is left, and nothing goes out.
        let mut only = Config::default();
        only.providers.insert("gw".into(), ProviderConfig { api_base: Some("http://10.0.0.5:8000/v1".into()), ..Default::default() });
        let model = add_model(&mut only, "gw", "m");
        set_main_model(&mut only, &model);
        remove_endpoint(&mut only, "gw");
        let rt = resolve_model_runtime(&only, None);
        assert!(main_model(&only).is_none() && no_address(&rt).is_some() && cannot_ask(&rt).is_some_and(|why| !why.contains("api.openai.com")));
        assert!(!adopt_main_model(&mut only), "nor does it come back with the next start");
    }

    #[test]
    fn a_chat_effort_overrides_the_preset_and_auto_keeps_it() {
        let mut c = Config::default();
        with_key(&mut c, "openai");
        with_key(&mut c, "deepseek");
        let preset = |model: &str, provider: &str, effort: Option<&str>| ModelPresetConfig { model: model.into(), provider: provider.into(), reasoning_effort: effort.map(Into::into), ..Default::default() };
        c.agents.defaults.model_presets.insert("big".into(), preset("gpt-5.2", "openai", Some("high")));
        c.agents.defaults.model_presets.insert("plain".into(), preset("gpt-4.1", "openai", None));
        c.agents.defaults.model_presets.insert("ds".into(), preset("deepseek-v4-flash", "deepseek", None));
        let seen = |p: &str, chat: Option<&str>| {
            let rt = resolve_for_chat(&c, Some(p), chat);
            (rt.reasoning_effort, rt.chat_effort, rt.preset_effort)
        };
        assert_eq!(seen("big", Some("low")), (Some("low".into()), true, Some("high".into())));
        assert_eq!(seen("big", None), (Some("high".into()), false, Some("high".into())), "Auto is the preset's own");
        assert_eq!(seen("big", Some("cao")), (Some("high".into()), false, Some("high".into())), "the preset's own level is no choice of the chat's");
        assert_eq!(seen("big", Some("max")).0.as_deref(), Some("max"), "gpt-5.2 takes all 7 effort levels including max");
        // A model that does not think stays as it is, and on its API.
        let rt = resolve_for_chat(&c, Some("plain"), Some("high"));
        assert_eq!((rt.reasoning_effort.as_deref(), rt.chat_effort, rt.api.as_str()), (None, false, "chat_completions"));
        // The level is set before the API is chosen: OpenAI's reasoning goes to the Responses API.
        let forced = resolve_model_runtime_with(&c, Some("plain"), Some("high"));
        assert_eq!((forced.api.as_str(), forced.chat_effort, forced.preset_effort.as_deref()), ("responses", true, None));
        // More thinking, more room to answer in.
        let (off, max) = (resolve_for_chat(&c, Some("ds"), Some("none")), resolve_for_chat(&c, Some("ds"), Some("max")));
        assert_eq!((off.max_tokens, max.max_tokens), (32_000, 256_000));
        assert_eq!((max.reasoning_effort.as_deref(), max.chat_effort), (Some("max"), true));
        // Calls behind the scenes do not think as the chat wants.
        let bg = background_runtime(&max, 1_000);
        assert_eq!((bg.reasoning_effort.as_deref(), bg.chat_effort), (Some("none"), false));
        let bg = background_runtime(&resolve_for_chat(&c, Some("big"), Some("xhigh")), 1_000);
        assert_eq!((bg.reasoning_effort.as_deref(), bg.chat_effort), (Some("low"), false));
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;

    fn cfg_with(providers: &[(&str, &str, &str)], model: &str) -> Config {
        let mut c = Config::default();
        c.agents.defaults.model = model.to_string();
        for (name, key, base) in providers {
            c.providers.insert(
                name.to_string(),
                ProviderConfig {
                    api_key: (!key.is_empty()).then(|| key.to_string()),
                    api_base: (!base.is_empty()).then(|| base.to_string()),
                    ..Default::default()
                },
            );
        }
        c
    }

    #[test]
    fn provider_matching_follows_upstream_rules() {
        let c = cfg_with(&[("deepseek", "k", ""), ("openrouter", "sk-or-x", "")], "deepseek-chat");
        assert_eq!(resolve_provider_name(&c, "auto", "deepseek-chat"), "deepseek");
        // An explicit prefix beats keywords.
        assert_eq!(resolve_provider_name(&c, "auto", "openrouter/deepseek/deepseek-chat"), "openrouter");
        // A local keyword needs a configured endpoint.
        let c = cfg_with(&[("groq", "k", "")], "llama3");
        assert_eq!(resolve_provider_name(&c, "auto", "ollama-thing"), "groq");
        let c = cfg_with(&[("ollama", "", "http://localhost:11434/v1"), ("vllm", "", "http://x:8000/v1")], "llama3");
        assert_eq!(resolve_provider_name(&c, "auto", "llama3"), "ollama");
        // Named custom endpoint.
        let c = cfg_with(&[("my-gw", "k", "https://gw.example/v1")], "my-gw/some-model");
        assert_eq!(resolve_provider_name(&c, "auto", "my-gw/some-model"), "my-gw");
        let rt = resolve_model_runtime(&c, None);
        assert_eq!(rt.model, "some-model");
        assert_eq!(rt.api_base, "https://gw.example/v1");
    }

    /// Runs the test `name` of this module once more, in a process that has only
    /// `keys` of all the variables providers read: set in this one, they would
    /// reach the tests beside it. True in that process.
    fn alone_with(name: &str, keys: &[(&str, &str)]) -> bool {
        const ALONE: &str = "PUNI_TEST_ALONE_WITH_KEYS";
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let test = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        for s in PROVIDER_SPECS.iter().filter(|s| !s.env_key.is_empty()) {
            cmd.env_remove(s.env_key);
        }
        let out = cmd.args([test.as_str(), "--exact"]).env(ALONE, "1").envs(keys.iter().copied()).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        false
    }

    /// What `model_list::list_models` asks `provider` with.
    fn asked(cfg: &Config, provider: &str) -> ResolvedModelRuntime {
        let mut c = cfg.clone();
        c.agents.defaults.provider = provider.into();
        c.agents.defaults.model = String::new();
        resolve_model_runtime(&c, None)
    }

    #[test]
    fn openais_key_in_the_environment_goes_to_openai_only() {
        if !alone_with("openais_key_in_the_environment_goes_to_openai_only", &[("OPENAI_API_KEY", "not-a-key")]) {
            return;
        }
        let cfg = Config::default();
        for s in PROVIDER_SPECS {
            let own = s.name == "openai";
            assert_eq!(asked(&cfg, s.name).api_key, if own { "not-a-key" } else { "" }, "{}", s.name);
            // What the model menu goes by when it lists the models of all providers.
            assert!(s.is_oauth || provider_ready(&cfg, s.name) == own, "{}", s.name);
        }
        // Until 0.7.2 the first gave AiHubMix, the second VolcEngine ("ark" in "spark").
        for model in ["o4-mini", "gpt-5.3-codex-spark", "gpt-4o-mini", "some-model"] {
            assert_eq!(resolve_provider_name(&cfg, "auto", model), "openai", "{model}");
        }
        let set = |rows: Vec<Value>| rows.iter().filter(|r| r["configured"] == true).map(|r| r["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(set(crate::media_ai::image_gen_providers_payload(&cfg)), ["ollama", "openai"], "Ollama needs no key");
        assert_eq!(set(crate::media_ai::transcription_providers_payload(&cfg)), ["openai"]);
        // A key typed in Settings works beside it as ever.
        for name in ["aihubmix", "siliconflow", "volcengine", "volcengine_coding_plan", "byteplus", "byteplus_coding_plan", "skywork"] {
            let typed = cfg_with(&[(name, "typed", "")], "m");
            assert!(provider_ready(&typed, name), "{name}");
            let rt = asked(&typed, name);
            assert_eq!((rt.api_key.as_str(), rt.api_base.as_str()), ("typed", find_provider_spec(name).unwrap().default_api_base));
            assert_eq!(resolve_provider_name(&typed, "auto", &format!("{name}/some-model")), name);
            assert_eq!(asked(&typed, "openai").api_key, "not-a-key");
        }
    }

    #[test]
    fn every_key_in_the_environment_goes_to_its_own_provider() {
        // Each variable holds its own name: a request then tells where its key is from.
        let keys: Vec<_> = PROVIDER_SPECS.iter().filter(|s| !s.env_key.is_empty()).map(|s| (s.env_key, s.env_key)).collect();
        if !alone_with("every_key_in_the_environment_goes_to_its_own_provider", &keys) {
            return;
        }
        let cfg = Config::default();
        for (name, key, base) in [
            ("openai", "OPENAI_API_KEY", "https://api.openai.com/"),
            ("aihubmix", "AIHUBMIX_API_KEY", "https://aihubmix.com/"),
            ("siliconflow", "SILICONFLOW_API_KEY", "https://api.siliconflow.cn/"),
            ("volcengine", "VOLCENGINE_API_KEY", "https://ark.cn-beijing.volces.com/"),
            ("volcengine_coding_plan", "VOLCENGINE_API_KEY", "https://ark.cn-beijing.volces.com/"),
            ("byteplus", "BYTEPLUS_API_KEY", "https://ark.ap-southeast.bytepluses.com/"),
            ("byteplus_coding_plan", "BYTEPLUS_API_KEY", "https://ark.ap-southeast.bytepluses.com/"),
            ("skywork", "APIFREE_API_KEY", "https://api.apifree.ai/"),
            ("minimax_anthropic", "MINIMAX_API_KEY", "https://api.minimax.io/"),
            // Its address is made from the region later.
            ("bedrock", "AWS_BEARER_TOKEN_BEDROCK", ""),
        ] {
            assert!(provider_ready(&cfg, name), "{name}");
            let rt = asked(&cfg, name);
            assert_eq!(rt.api_key, key, "{name}");
            assert!(rt.api_base.starts_with(base), "{name}: {}", rt.api_base);
        }
        let typed = cfg_with(&[("siliconflow", "typed", "")], "m");
        assert_eq!(asked(&typed, "siliconflow").api_key, "typed", "Settings go before the environment");
        // vLLM runs wherever the user says; before he has, its key goes nowhere.
        assert!(!provider_ready(&cfg, "vllm"));
        assert_eq!(asked(&cfg, "vllm").api_key, "");
        let own = cfg_with(&[("vllm", "", "http://10.0.0.5:8000/v1")], "m");
        assert!(provider_ready(&own, "vllm"));
        let rt = asked(&own, "vllm");
        assert_eq!((rt.api_key.as_str(), rt.api_base.as_str()), ("HOSTED_VLLM_API_KEY", "http://10.0.0.5:8000/v1"));
    }

    /// `"apiKey": "${OPENROUTER_API_KEY}"`, as nanobot's documentation has it.
    #[test]
    fn a_value_from_the_environment_is_filled_in_for_a_request() {
        if !alone_with("a_value_from_the_environment_is_filled_in_for_a_request", &[("PUNI_TEST_KEY", "sk-or-mine "), ("PUNI_TEST_HOST", "gw.example")]) {
            return;
        }
        let mut cfg = cfg_with(&[("openrouter", "${PUNI_TEST_KEY}", ""), ("my-gw", "typed", "https://${PUNI_TEST_HOST}/v1")], "some-model");
        let gw = cfg.providers.get_mut("my-gw").unwrap();
        gw.extra_headers = Some(HashMap::from([("X-Key".to_string(), "k=${PUNI_TEST_KEY}".to_string())]));
        gw.extra_body = Some(serde_json::json!({ "from": ["${PUNI_TEST_HOST}", 1], "say": "Hello ${WHO_IS_NOT_SET}" }));
        let rt = asked(&cfg, "openrouter");
        assert_eq!((rt.api_key.as_str(), no_address(&rt)), ("sk-or-mine", None));
        let rt = asked(&cfg, "my-gw");
        assert_eq!((rt.api_base.as_str(), rt.api_key.as_str(), rt.extra_headers["X-Key"].as_str()), ("https://gw.example/v1", "typed", "k=sk-or-mine"));
        assert_eq!((rt.extra_body.clone(), no_address(&rt)), (Some(serde_json::json!({ "from": ["gw.example", 1], "say": "Hello ${WHO_IS_NOT_SET}" })), None));
        // OpenRouter is known by its keys, however they are written down. (Bedrock
        // would come first else.)
        assert_eq!(resolve_provider_name(&cfg_with(&[("openrouter", "${PUNI_TEST_KEY}", ""), ("bedrock", "typed", "")], "m"), "auto", "some-model"), "openrouter");
        // One that is not set is named, and nothing goes out with its name for a key.
        for cfg in [cfg_with(&[("openrouter", "${PUNI_NOT_SET}", "")], "m"), cfg_with(&[("openrouter", "typed", "https://${PUNI_NOT_SET}/v1")], "m")] {
            let why = no_address(&asked(&cfg, "openrouter")).unwrap();
            assert!(why.contains("PUNI_NOT_SET") && why.contains("OpenRouter"), "{why}");
        }
        // What only looks a little like it is a key as any other, and so is one with
        // such a piece in it that somebody has made up.
        for key in ["pa$$w0rd", "a${", "${}", "${b c}", "$HOME", "${1}", "p${ab}9x", "${ab}9x", "p${ab}", "${ab}${cd}", "Bearer p${ab}", "ếẾ${ab}"] {
            let rt = asked(&cfg_with(&[("openrouter", key, "")], "m"), "openrouter");
            assert_eq!((rt.api_key.as_str(), no_address(&rt)), (key, None));
        }
        // Headers and the query go the same way.
        for (value, named) in [("${PUNI_NOT_SET}", true), ("Bearer ${PUNI_NOT_SET}", true), (" bearer  ${PUNI_NOT_SET} ", true), ("p${ab}9x", false), ("Bearer p${ab}9x", false), ("Bearer ", false), ("", false)] {
            for in_query in [false, true] {
                let mut cfg = cfg_with(&[("my-gw", "typed", "https://gw.example/v1")], "m");
                let (gw, map) = (cfg.providers.get_mut("my-gw").unwrap(), Some(HashMap::from([("X-Key".to_string(), value.to_string())])));
                *(if in_query { &mut gw.extra_query } else { &mut gw.extra_headers }) = map;
                let rt = asked(&cfg, "my-gw");
                assert_eq!(no_address(&rt).is_some_and(|why| why.contains("PUNI_NOT_SET")), named, "{value}");
                assert!(named || no_address(&rt).is_none() && rt.extra_headers.values().chain(rt.extra_query.values()).any(|v| v == value), "{value}");
            }
        }
    }

    #[test]
    fn what_the_user_entered_goes_before_keys_in_the_environment() {
        // Somebody may have set them for the microphone or another program.
        let keys = [("SILICONFLOW_API_KEY", "not-a-key"), ("VOLCENGINE_API_KEY", "not-a-key")];
        if !alone_with("what_the_user_entered_goes_before_keys_in_the_environment", &keys) {
            return;
        }
        let gateway = ("siliconflow", "", "https://api.siliconflow.cn/v1");
        let cases: &[(&[(&str, &str, &str)], &str, &str)] = &[
            (&[("openai", "typed", "")], "o4-mini", "openai"),
            (&[("custom", "", "http://10.0.0.5:8000/v1")], "my-model", "custom"),
            (&[("my-gw", "", "http://10.0.0.5:9000/v1")], "my-model", "my-gw"),
            // "ark" is in it.
            (&[("openai", "typed", "")], "gpt-5.3-codex-spark", "openai"),
            // An address without a key counts, but less than a key.
            (&[("volcengine", "", "https://ark.example/v3")], "my-model", "volcengine"),
            (&[gateway, ("openai", "typed", "")], "o4-mini", "openai"),
            // The other side: the environment is asked where nothing else fits.
            (&[], "my-model", "siliconflow"),
            (&[], "gpt-5.3-codex-spark", "volcengine"),
            (&[("openai", "typed", "")], "volcengine/some-model", "volcengine"),
            (&[("openai", "typed", "")], "siliconflow-model", "siliconflow"),
            (&[("siliconflow", "typed", ""), ("openai", "typed", "")], "my-model", "siliconflow"),
        ];
        for &(entered, model, provider) in cases {
            assert_eq!(resolve_provider_name(&cfg_with(entered, model), "auto", model), provider, "{model} with {entered:?}");
        }
    }

    /// A key is pasted before the address: until 0.7.2 it went to OpenAI.
    #[test]
    fn a_key_goes_nowhere_before_there_is_an_address() {
        for name in ["my-gw", "custom", "azure_openai", "vllm"] {
            let key_only = cfg_with(&[(name, "typed", "")], "m");
            let rt = asked(&key_only, name);
            assert_eq!(rt.api_base, "", "{name}");
            assert!(no_address(&rt).is_some_and(|why| why.contains("https://api.openai.com/v1")), "{name}");
            assert!(!provider_ready(&key_only, name) && without_address(&key_only) == [name], "{name}");
            // The model menu shows such a model still, and the chat says what is missing.
            assert_eq!(resolve_provider_name(&key_only, "auto", "my-model"), name);
            // (A blank is no address.)
            assert!(!provider_ready(&cfg_with(&[(name, "typed", " ")], "m"), name));
            let own = cfg_with(&[(name, "typed", "https://gw.example/v1")], "m");
            let rt = asked(&own, name);
            assert_eq!((rt.api_base.as_str(), rt.api_key.as_str(), no_address(&rt)), ("https://gw.example/v1", "typed", None));
            assert!(provider_ready(&own, name) && without_address(&own).is_empty(), "{name}");
        }
        // An endpoint that was removed while a model of it stayed: the chat went there, too.
        assert!(no_address(&asked(&Config::default(), "removed-gw")).is_some());
        let mut orphan = Config::default();
        let model = add_model(&mut orphan, "removed-gw", "house-model");
        set_main_model(&mut orphan, &model);
        for preset in [None, Some("house-model"), Some("gone, too")] {
            let rt = resolve_model_runtime(&orphan, preset);
            assert_eq!((rt.api_base.as_str(), rt.api_key.as_str()), ("", ""), "{preset:?}");
            let why = no_address(&rt).unwrap();
            assert!(why.contains("house-model") && why.contains("/model") && !why.contains("openai"), "{why}");
        }
        // All the others have an address of their own, or make one (Bedrock).
        for s in PROVIDER_SPECS.iter().filter(|s| !["custom", "azure_openai", "vllm"].contains(&s.name)) {
            let cfg = cfg_with(&[(s.name, "typed", "")], "m");
            let rt = asked(&cfg, s.name);
            assert_eq!((rt.api_base.as_str(), no_address(&rt)), (s.default_api_base, None), "{}", s.name);
            assert!(provider_ready(&cfg, s.name) && without_address(&cfg).is_empty(), "{}", s.name);
        }
        // "Automatic" takes one that can be asked before one that cannot.
        let both = cfg_with(&[("custom", "typed", ""), ("openai", "typed", "")], "my-model");
        assert_eq!(resolve_provider_name(&both, "auto", "my-model"), "openai");
    }

    #[test]
    fn helper_calls_use_their_preset_or_the_chats_model_thinking_little() {
        let mut c = cfg_with(&[("openai", "sk-x", "")], "gpt-4.1");
        let preset = |model: &str, effort: Option<&str>| ModelPresetConfig { model: model.into(), provider: "openai".into(), reasoning_effort: effort.map(Into::into), ..Default::default() };
        c.agents.defaults.model_presets.insert("big".into(), preset("gpt-5.1", Some("high")));
        c.agents.defaults.model_presets.insert("auto".into(), preset("gpt-5-mini", None));
        c.agents.defaults.model_presets.insert("small".into(), preset("gpt-4.1-nano", Some("medium")));
        let seen = |c: &Config, session: Option<&str>| {
            let rt = utility_runtime(c, session);
            (rt.model, rt.max_tokens, rt.reasoning_effort)
        };
        assert_eq!(seen(&c, None), ("gpt-4.1".into(), 1_500, None));
        assert_eq!(seen(&c, Some("big")), ("gpt-5.1".into(), 1_500, Some("low".into())));
        assert_eq!(seen(&c, Some("auto")), ("gpt-5-mini".into(), 1_500, Some("low".into())));
        c.agents.defaults.max_tokens = 600;
        assert_eq!(seen(&c, None).1, 600);
        // A preset of its own is used, also with little room and no thinking;
        // a name that is gone is not.
        c.agents.defaults.utility_model = "small".into();
        assert_eq!(seen(&c, Some("big")), ("gpt-4.1-nano".into(), 1_500, Some("low".into())));
        assert!(utility_runtime(&c, None).background);
        // "none" only where the wire can carry it; DeepSeek is told to stop thinking.
        let mut g = c.clone();
        g.agents.defaults.utility_model = String::new();
        g.agents.defaults.model_presets.insert("gem".into(), ModelPresetConfig { model: "gemini-2.5-flash".into(), provider: "openai".into(), reasoning_effort: Some("high".into()), ..Default::default() });
        g.agents.defaults.model_presets.insert("ds".into(), ModelPresetConfig { model: "deepseek-v4-flash".into(), provider: "openai".into(), reasoning_effort: Some("xhigh".into()), ..Default::default() });
        assert_eq!(utility_runtime(&g, Some("gem")).reasoning_effort.as_deref(), Some("low"));
        assert_eq!(utility_runtime(&g, Some("ds")).reasoning_effort.as_deref(), Some("none"));
        c.agents.defaults.utility_model = "deleted".into();
        assert_eq!(seen(&c, None).0, "gpt-4.1");
        // Both keys are written and read in camelCase, and default to working.
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(v["agents"]["defaults"]["utilityModel"], "deleted");
        assert_eq!(v["agents"]["defaults"]["memoryReview"], true);
        let old: Config = serde_json::from_str(r#"{"agents":{"defaults":{"model":"m"}}}"#).unwrap();
        assert!(old.agents.defaults.memory_review && old.agents.defaults.utility_model.is_empty());
    }

    #[test]
    fn runtime_picks_api_and_merges_overrides() {
        let mut c = cfg_with(&[("openai", "sk-x", "")], "gpt-5.1");
        c.agents.defaults.provider = "openai".into();
        let rt = resolve_model_runtime(&c, None);
        assert_eq!(rt.api, "responses");
        assert!(rt.chat_fallback);
        c.agents.defaults.model = "gpt-4.1".into();
        assert_eq!(resolve_model_runtime(&c, None).api, "chat_completions");

        let mut c = cfg_with(&[("custom", "k", "https://api.example/v1")], "kaiz/deepseek-ai/x");
        c.agents.defaults.provider = "custom".into();
        c.network.proxy = Some("127.0.0.1:8080".into());
        let pc = c.providers.get_mut("custom").unwrap();
        pc.use_proxy = true;
        pc.extra_body = Some(serde_json::json!({"a": {"b": 1}}));
        let rt = resolve_model_runtime(&c, None);
        assert_eq!(rt.model, "kaiz/deepseek-ai/x");
        assert_eq!(rt.api, "chat_completions");
        assert_eq!(rt.proxy.as_deref(), Some("http://127.0.0.1:8080"));

        let mut base = serde_json::json!({"a": {"b": 1, "c": 2}});
        deep_merge(&mut base, serde_json::json!({"a": {"b": 3}, "d": 4}));
        assert_eq!(base, serde_json::json!({"a": {"b": 3, "c": 2}, "d": 4}));
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;

    const MINE: &str = r#"{ "agents": { "defaults": { "autoLimits": true } }, "providers": { "openai": { "apiKey": "sk-mine" } } }"#;

    fn folder(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("punibot-config-{tag}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn key(cfg: &Config) -> Option<&str> {
        cfg.providers.get("openai").and_then(|p| p.api_key.as_deref())
    }

    /// The files beside config.json that begin so, with what they hold.
    fn beside(dir: &Path, start: &str) -> Vec<Vec<u8>> {
        fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(start)).map(|e| fs::read(e.path()).unwrap()).collect()
    }

    #[test]
    fn a_file_with_a_typing_error_is_copied_before_the_defaults_replace_it() {
        let dir = folder("typo");
        let path = dir.join("config.json");
        let typo = MINE.replace("} }, \"providers\"", "} },\n, \"providers\"");
        fs::write(&path, &typo).unwrap();
        let (found, trouble) = load_from(&path);
        let said = trouble.expect("the user hears of it").text();
        assert!(said.contains("2") && said.contains("/restart") && said.contains("config.broken-"), "{said}");
        assert_eq!(key(&found.cfg), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), typo, "nothing is written over by the start itself");
        assert!(save_to(&path, &found.cfg).unwrap().is_none(), "the copy is there already");
        assert_eq!(beside(&dir, "config.broken-"), [typo.as_bytes()]);
        // `/restart` with such a file changes nothing, and says where the error is.
        fs::write(&path, &typo).unwrap();
        let why = reload_from(&path).err().unwrap().text();
        assert!(why.contains("2"), "{why}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_last_good_settings_stand_in_for_a_file_that_is_broken() {
        for (tag, broken) in [("comma", MINE.replace("{ \"openai\"", "{, \"openai\"").into_bytes()), ("zeros", vec![0; 200]), ("empty", Vec::new()), ("list", b"[1, 2]".to_vec())] {
            let dir = folder(tag);
            let path = dir.join("config.json");
            fs::write(&path, MINE).unwrap();
            let (found, trouble) = load_from(&path);
            assert!(trouble.is_none() && key(&found.cfg) == Some("sk-mine"));
            fs::write(&path, &broken).unwrap();
            let (found, trouble) = load_from(&path);
            assert!(trouble.is_some(), "{tag}");
            assert_eq!(key(&found.cfg), Some("sk-mine"), "{tag}");
            save_to(&path, &found.cfg).unwrap();
            assert_eq!(key(&load_from(&path).0.cfg), Some("sk-mine"), "{tag}");
            let copies = beside(&dir, "config.broken-");
            assert_eq!(copies, if blank(&broken) { vec![] } else { vec![broken] }, "{tag}");
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_file_in_the_old_code_page_keeps_its_keys() {
        let dir = folder("ansi");
        let path = dir.join("config.json");
        let mut ansi = MINE.replace("sk-mine\"", "sk-mine\", \"note\": \"ti@ng\"").into_bytes();
        let at = ansi.iter().position(|b| *b == b'@').unwrap();
        ansi[at] = 0xEA;
        fs::write(&path, &ansi).unwrap();
        let (found, trouble) = load_from(&path);
        assert_eq!(key(&found.cfg), Some("sk-mine"));
        assert!(trouble.unwrap().text().contains("UTF-8"));
        assert_eq!(beside(&dir, "config.broken-"), [ansi]);
        // As `>` writes it in PowerShell 5.1: all there.
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(MINE.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        fs::write(&path, utf16).unwrap();
        let (found, trouble) = load_from(&path);
        assert!(trouble.is_none() && key(&found.cfg) == Some("sk-mine"));
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_another_program_holds_is_never_replaced_by_the_defaults() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = folder("held");
        let path = dir.join("config.json");
        fs::write(&path, MINE).unwrap();
        let hold = || fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let held = hold();
        let (found, trouble) = load_from(&path);
        assert!(trouble.is_some() && key(&found.cfg).is_none());
        assert!(save_to(&path, &found.cfg).is_err(), "still held");
        drop(held);
        // It can be read now, and what PUNI runs with knows nothing of it.
        assert!(save_to(&path, &found.cfg).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), MINE);
        let (found, _) = reload_from(&path).ok().unwrap();
        assert_eq!(key(&found.cfg), Some("sk-mine"));
        save_to(&path, &found.cfg).unwrap();
        // The next time the last good settings stand in, and nothing gets lost.
        let held = hold();
        let (found, _) = load_from(&path);
        assert_eq!(key(&found.cfg), Some("sk-mine"));
        drop(held);
        assert!(save_to(&path, &found.cfg).unwrap().is_none());
        // Open as most programs open a file: it can be read, but not replaced.
        let held = fs::OpenOptions::new().read(true).share_mode(3).open(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let mut other = found.cfg.clone();
        other.agents.defaults.model = "m".into();
        let why = save_to(&path, &other).unwrap_err().to_string();
        assert!(why.contains("config.json") && !why.contains("os error"), "{why}");
        assert_eq!(fs::read(&path).unwrap(), before);
        drop(held);
        assert!(save_to(&path, &other).unwrap().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn what_was_changed_by_hand_is_kept_when_the_settings_are_saved_over_it() {
        let dir = folder("hand");
        let path = dir.join("config.json");
        fs::write(&path, MINE).unwrap();
        let (mut found, _) = load_from(&path);
        let by_hand = MINE.replace("sk-mine", "sk-new");
        fs::write(&path, &by_hand).unwrap();
        found.cfg.agents.defaults.model = "m".into();
        let copy = save_to(&path, &found.cfg).unwrap().expect("a copy of it");
        assert_eq!(fs::read_to_string(copy).unwrap(), by_hand);
        // PUNI's own saves make no copies.
        found.cfg.agents.defaults.model = "n".into();
        assert!(save_to(&path, &found.cfg).unwrap().is_none());
        assert_eq!(beside(&dir, "config.edited-").len(), 1);
        assert_eq!(load_from(&path).0.cfg.agents.defaults.model, "n");
        assert_eq!(fs::read(last_good(&path)).unwrap(), fs::read(&path).unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_file_is_a_first_start_only_when_nothing_is_known_of_it() {
        let dir = folder("first");
        let path = dir.join("config.json");
        let (_, trouble) = load_from(&path);
        assert!(trouble.is_none() && path.is_file());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2, "itself, and what stands in for it");
        // Taken away by hand or by an antivirus: what it held last goes on, at a
        // start and on `/restart`, and the user hears of it.
        fs::write(&path, MINE).unwrap();
        load_from(&path);
        let ways: [fn(&Path) -> (Found, Option<Trouble>); 2] = [load_from, |path: &Path| reload_from(path).ok().unwrap()];
        for read in ways {
            fs::remove_file(&path).unwrap();
            let (found, trouble) = read(&path);
            assert_eq!(key(&found.cfg), Some("sk-mine"));
            let said = trouble.expect("the user hears of it").text();
            assert!(said.contains("config.json") && said.contains("config.last-good.json"), "{said}");
            let (found, trouble) = load_from(&path);
            assert!(trouble.is_none() && key(&found.cfg) == Some("sk-mine"), "it is back");
            // Nobody else has written there: the next save makes no copy.
            assert!(save_to(&path, &found.cfg).unwrap().is_none());
        }
        // `/restart` with neither of them does not take the default ones.
        fs::remove_file(&path).unwrap();
        fs::remove_file(last_good(&path)).unwrap();
        assert!(matches!(reload_from(&path), Err(Unread::Gone)) && !path.exists());
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod compat_tests {
    use super::*;
    use serde_json::json;

    /// `timeout` is nanobot's name for `maxRuntime`, which PUNI has written into
    /// the file: until 0.7.2 the two together cost every key and model.
    #[test]
    fn a_setting_may_stand_under_two_names() {
        let limit = |exec: Value| {
            let (cfg, dropped) = config_from_value_lenient(json!({ "providers": { "openai": { "apiKey": "k" } }, "tools": { "exec": exec } }));
            assert!(cfg.providers.contains_key("openai") && dropped.is_empty(), "{dropped:?}");
            cfg.tools.exec.max_runtime
        };
        assert_eq!(limit(json!({ "maxRuntime": 7200, "timeout": 900 })), 7200, "PUNI's own goes first");
        assert_eq!(limit(json!({ "maxRuntime": null, "max_runtime": 800, "timeout": 900 })), 800);
        assert_eq!((limit(json!({ "timeout": 900 })), limit(json!({ "max_runtime": 900 }))), (900, 900));
        // Whoever gives a field another name puts it into `NAMES`.
        let aliases = include_str!("config.rs").lines().filter(|l| l.trim_start().starts_with("#[serde(") && l.contains("alias =")).flat_map(|l| l.split("alias = \"").skip(1)).filter_map(|a| a.split('"').next());
        let known: Vec<&str> = NAMES.iter().flat_map(|(_, names)| names[1..].iter().copied()).collect();
        for alias in aliases {
            assert!(known.contains(&alias), "{alias}");
        }
    }

    /// Whatever is wrong in the file: the rest of it counts, and it is never
    /// taken for whole.
    #[test]
    fn what_cannot_be_read_never_passes_for_whole() {
        let dir = std::env::temp_dir().join(format!("punibot-config-odd-{}", uuid::Uuid::new_v4().simple()));
        let path = dir.join("config.json");
        let odd = [
            ("/tools/exec/maxRuntime", json!({ "a": 1 })),
            ("/tools/exec", json!([1])),
            ("/tools", json!("x")),
            ("/gateway", json!({ "port": { "a": { "b": 1 } }, "heartbeat": 3 })),
            ("/agents/defaults/fallbackModels", json!({ "a": 1 })),
            ("/agents/defaults/modelPresets/m/maxTokens", json!("auto")),
            ("/network", json!([])),
        ];
        for (at, wrong) in odd {
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let mut v = json!({
                "agents": { "defaults": { "autoLimits": true, "fallbackModels": [], "modelPresets": { "m": { "model": "x", "provider": "openai", "maxTokens": 5 } } } },
                "providers": { "openai": { "apiKey": "sk-mine" } }, "tools": { "exec": { "maxRuntime": 1 } }, "gateway": {}, "network": {}
            });
            *v.pointer_mut(at).unwrap() = wrong;
            fs::write(&path, v.to_string()).unwrap();
            let (found, trouble) = load_from(&path);
            assert_eq!(found.cfg.providers["openai"].api_key.as_deref(), Some("sk-mine"), "{at}");
            assert_eq!(found.cfg.agents.defaults.model_presets["m"].model, "x", "{at}");
            assert!(trouble.is_some() && !found.dropped.is_empty(), "{at}");
            assert!(!last_good(&path).exists(), "{at}: it is no good one");
            save_to(&path, &found.cfg).unwrap();
            let kept = fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("config.broken-")).any(|e| fs::read(e.path()).unwrap() == v.to_string().into_bytes());
            assert!(kept, "{at}: a copy is there before the save loses it");
        }
        // Nothing of it can be used: that is no settings with their defaults.
        assert!(read_value(json!([1])).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_keys_survive_a_round_trip() {
        let v = json!({
            "agents": { "defaults": { "model": "m", "futureKnob": 3 }, "newSection": { "a": 1 } },
            "tools": { "web": { "search": { "provider": "brave", "newOpt": true } } },
            "topLevelThing": "x"
        });
        let cfg: Config = serde_json::from_value(v).unwrap();
        let back = serde_json::to_value(&cfg).unwrap();
        assert_eq!(back["agents"]["defaults"]["futureKnob"], 3);
        assert_eq!(back["agents"]["newSection"]["a"], 1);
        assert_eq!(back["tools"]["web"]["search"]["newOpt"], true);
        assert_eq!(back["topLevelThing"], "x");
        assert_eq!(back["agents"]["defaults"]["model"], "m");
    }

    #[test]
    fn a_wrong_value_drops_only_itself() {
        let v = json!({
            "agents": { "defaults": { "model": "keep-me", "maxTokens": "lots" } },
            "providers": { "openai": { "apiKey": "k" } },
            "gateway": { "port": "not a number" }
        });
        let (cfg, dropped) = config_from_value_lenient(v);
        assert_eq!(cfg.agents.defaults.model, "keep-me");
        assert_eq!(cfg.providers["openai"].api_key.as_deref(), Some("k"));
        assert_eq!(cfg.agents.defaults.max_tokens, AgentDefaults::default().max_tokens);
        assert!(dropped.contains(&"agents.defaults.maxTokens".to_string()), "{dropped:?}");
        assert!(dropped.contains(&"gateway.port".to_string()), "{dropped:?}");
    }

    #[test]
    fn old_default_limits_become_automatic_once() {
        let old = json!({ "agents": { "defaults": { "model": "m", "maxTokens": 8192, "contextWindowTokens": 128000, "modelPresets": {
            "a": { "model": "x", "maxTokens": 8192, "contextWindowTokens": 200000 }, "b": { "model": "y", "maxTokens": 4096, "contextWindowTokens": 128000 } } } } });
        let mut c = config_from_value_lenient(old).0;
        adopt_auto_limits(&mut c);
        // The old limits of commands, once defaults, go in any file; own ones stay.
        let limits = |v: Value| {
            let mut c = config_from_value_lenient(json!({ "agents": { "defaults": { "autoLimits": true } }, "tools": { "exec": v } })).0;
            adopt_auto_limits(&mut c);
            (c.tools.exec.max_runtime, c.tools.exec.max_runtime_limit)
        };
        assert_eq!(limits(json!({ "maxRuntime": 120, "maxRuntimeLimit": 600 })), (3600, 86400));
        assert_eq!(limits(json!({ "maxRuntime": 300, "maxRuntimeLimit": 600 })), (300, 600));
        let d = &c.agents.defaults;
        let limits = |p: &ModelPresetConfig| (p.max_tokens, p.context_window_tokens);
        assert_eq!((d.max_tokens, d.context_window_tokens), (0, 0));
        assert_eq!((limits(&d.model_presets["a"]), limits(&d.model_presets["b"])), ((0, 200_000), (4096, 0)), "what was really chosen stays");
        // 0 is saved as 0, and the request never asks for an answer of no tokens.
        let saved = serde_json::to_value(&c).unwrap();
        assert_eq!(saved["agents"]["defaults"]["maxTokens"], 0);
        let rt = resolve_model_runtime(&c, None);
        assert!(rt.max_tokens >= 4096 && rt.context_window_tokens >= 32_000);
        assert_eq!(resolve_model_runtime(&c, Some("b")).max_tokens, 4096);
        // Chosen again by hand: it stays over the next start.
        let mut c: Config = serde_json::from_value(saved).unwrap();
        c.agents.defaults.max_tokens = 8192;
        let mut c: Config = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
        adopt_auto_limits(&mut c);
        assert_eq!(c.agents.defaults.max_tokens, 8192);
        // A new config is automatic from the start.
        let mut c = Config::default();
        adopt_auto_limits(&mut c);
        assert_eq!((c.agents.defaults.max_tokens, ModelPresetConfig::default().context_window_tokens), (0, 0));
    }

    #[test]
    fn imports_chosen_parts_of_a_nanobot_config() {
        let dir = std::env::temp_dir().join(format!("punibot-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            json!({
                "agents": { "defaults": { "model": "anthropic/claude", "provider": "anthropic", "workspace": "~/.nanobot/workspace" } },
                "providers": { "anthropic": { "apiKey": "sk-x" }, "empty": {} },
                "channels": {
                    "telegram": { "enabled": true, "token": "t" },
                    "discord": { "enabled": false, "token": "" },
                    "slack": { "enabled": true, "groupPolicy": "mention", "dm": { "enabled": true, "policy": "open", "allowFrom": [] } }
                },
                "tools": { "mcpServers": { "fs": { "command": "npx" } }, "exec": { "enable": false } }
            })
            .to_string(),
        )
        .unwrap();
        let preview = preview_nanobot_import(&path).unwrap();
        assert_eq!(preview.providers, vec!["anthropic".to_string()]);
        assert_eq!(preview.channels, vec!["slack".to_string(), "telegram".to_string()]);
        assert_eq!(preview.mcp_servers, vec!["fs".to_string()]);
        let mut current = Config::default();
        current.agents.defaults.workspace = "C:/pb/ws".into();
        current.tools.mcp_servers.insert("mine".into(), json!({ "url": "https://x" }));
        let choice = ImportChoice { models: true, channels: true, mcp: true, tools: false, workspace: false };
        let out = import_from_nanobot(&path, &current, choice).unwrap();
        assert_eq!(out.agents.defaults.model, "anthropic/claude");
        assert_eq!(out.providers["anthropic"].api_key.as_deref(), Some("sk-x"));
        assert_eq!(out.agents.defaults.workspace, "C:/pb/ws");
        assert!(out.tools.mcp_servers.contains_key("fs") && out.tools.mcp_servers.contains_key("mine"));
        assert!(out.tools.exec.enable, "tools not chosen, exec stays");
        assert_eq!(out.channels["telegram"], json!({ "enabled": true, "token": "t" }));
        let slack = json!({ "enabled": true, "groupPolicy": "mention", "dm": { "enabled": true, "allowFrom": [] } });
        assert_eq!(out.channels["slack"], slack, "a default of nanobot opens no door");
        assert!(!out.channels.contains_key("discord") && !out.providers.contains_key("empty"), "nobody has set these up");
        let ws = import_from_nanobot(&path, &current, ImportChoice { models: false, channels: false, mcp: false, tools: false, workspace: true }).unwrap();
        assert!(ws.agents.defaults.workspace.ends_with("workspace") && !ws.agents.defaults.workspace.starts_with('~'));
        let _ = std::fs::remove_dir_all(dir);
    }

    const ALL: ImportChoice = ImportChoice { models: true, channels: true, mcp: true, tools: true, workspace: false };

    /// The settings `mine` after nanobot's `theirs` were brought over them, and
    /// what is said to be replaced.
    fn imported(theirs: Value, mine: Value) -> (Config, Vec<String>) {
        let dir = std::env::temp_dir().join(format!("punibot-import-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        fs::write(&path, theirs.to_string()).unwrap();
        let (mine, dropped) = config_from_value_lenient(mine);
        assert!(dropped.is_empty(), "{dropped:?}");
        let out = import_from_nanobot(&path, &mine, ALL).unwrap();
        let _ = fs::remove_dir_all(dir);
        let replaced = import_replaces(&mine, &out);
        (out, replaced)
    }

    /// nanobot writes down every provider, channel and setting it knows.
    #[test]
    fn what_is_empty_in_nanobot_replaces_nothing_here() {
        let theirs = json!({
            "providers": {
                "openai": { "apiKey": "sk-nano", "apiBase": null }, "deepseek": { "apiKey": null, "apiBase": null, "useProxy": false },
                "groq": { "apiKey": null, "apiBase": "https://api.groq.com/openai/v1" }, "lmStudio": { "apiKey": null, "apiBase": "http://localhost:1234/v1" }
            },
            "channels": { "sendProgress": false, "telegram": { "enabled": false, "token": "" }, "discord": { "enabled": true, "token": "" }, "matrix": { "enabled": false } },
            "network": { "proxy": null },
            "tools": {
                "restrictToWorkspace": true, "web": { "search": { "provider": "tavily", "apiKey": "", "maxResults": 9 } }, "exec": { "timeout": 120, "maxRuntimeLimit": 600, "pathAppend": "" },
                "imageGeneration": { "enabled": false }, "mcpServers": { "fs": { "command": "npx", "disabled": true }, "blank": { "command": "", "url": "" } }
            }
        });
        let mine = json!({
            "providers": { "deepseek": { "apiKey": "sk-mine" }, "groq": { "apiKey": "gsk-mine" } },
            "channels": { "sendProgress": true, "telegram": { "enabled": true, "token": "bot-mine" }, "discord": { "enabled": true, "token": "d-mine" } },
            "network": { "proxy": "http://127.0.0.1:1" },
            "tools": {
                "coding": { "approval": "ask" }, "skills": { "otherClis": false }, "web": { "search": { "provider": "brave", "apiKey": "b-mine" } }, "exec": { "maxRuntime": 7200 },
                "imageGeneration": { "enabled": true }, "mcpServers": { "fs": { "command": "mine" } }
            }
        });
        let (out, replaced) = imported(theirs.clone(), mine.clone());
        let key = |name: &str| out.providers.get(name).and_then(|p| p.api_key.as_deref());
        assert_eq!((key("deepseek"), key("groq"), key("openai")), (Some("sk-mine"), Some("gsk-mine"), Some("sk-nano")));
        assert_eq!(out.providers["lm_studio"].api_base.as_deref(), Some("http://localhost:1234/v1"), "under the name PUNI knows it by");
        assert_eq!((&out.channels["telegram"], &out.channels["discord"]), (&mine["channels"]["telegram"], &mine["channels"]["discord"]));
        assert!(out.channels["sendProgress"] == true && !out.channels.contains_key("matrix"));
        assert_eq!(out.network.proxy.as_deref(), Some("http://127.0.0.1:1"));
        let t = &out.tools;
        assert_eq!((t.coding.approval.as_str(), t.skills.other_clis, t.exec.max_runtime, t.image_generation.enabled), ("ask", false, 7200, true));
        assert_eq!((t.web.search.provider.as_str(), t.web.search.api_key.as_deref(), t.web.search.max_results), ("brave", Some("b-mine"), 9), "a key stays with its service");
        assert_eq!(t.mcp_servers.iter().map(|(k, v)| (k.as_str(), v["command"].as_str().unwrap())).collect::<Vec<_>>(), [("fs", "mine")]);
        assert!(replaced.is_empty(), "{replaced:?}");
        let (old, _) = imported(json!({ "tools": { "exec": { "timeout": 60 } } }), mine);
        assert_eq!(old.tools.exec.max_runtime, 7200, "what older versions of nanobot write down");
        // Into settings of a first start all of it goes that is set up there.
        let (out, replaced) = imported(theirs, json!({}));
        assert_eq!(out.providers.keys().collect::<Vec<_>>(), ["groq", "lm_studio", "openai"]);
        assert!(out.channels["sendProgress"] == false && out.channels.contains_key("discord") && out.tools.mcp_servers.contains_key("fs"));
        assert_eq!((out.tools.exec.max_runtime, out.tools.exec.max_runtime_limit), (3600, 86400));
        assert!(replaced.is_empty(), "{replaced:?}");
    }

    /// The other side: what is really set up there comes over, and what it takes
    /// the place of is said beforehand.
    #[test]
    fn what_an_import_replaces_is_named() {
        let theirs = json!({
            "providers": { "openai": { "apiKey": "sk-nano" } }, "channels": { "telegram": { "enabled": true, "token": "bot-nano" } },
            "tools": { "restrictToWorkspace": false, "web": { "search": { "provider": "tavily", "apiKey": "t-nano" } }, "exec": { "timeout": 900 }, "mcpServers": { "fs": { "command": "npx" } } }
        });
        let mine = json!({
            "providers": { "openai": { "apiKey": "sk-mine", "apiBase": "https://gate.example/v1" }, "deepseek": { "apiKey": "sk-d" } },
            "channels": { "telegram": { "enabled": true, "token": "bot-mine" }, "slack": { "enabled": false } },
            "tools": { "web": { "search": { "provider": "searxng", "baseUrl": "http://10.0.0.5" } }, "mcpServers": { "fs": { "command": "mine" } } }
        });
        let (out, replaced) = imported(theirs, mine);
        assert_eq!((out.providers["openai"].api_key.as_deref(), out.providers["openai"].api_base.as_deref()), (Some("sk-nano"), None), "the key goes to no address of another");
        assert_eq!((out.channels["telegram"]["token"].as_str(), out.tools.exec.max_runtime), (Some("bot-nano"), 900));
        assert_eq!((out.tools.web.search.provider.as_str(), out.tools.web.search.base_url.as_deref()), ("tavily", None));
        let said = replaced.join("; ");
        for word in ["OpenAI", "Telegram", "fs", "restrictToWorkspace", "web.search.provider"] {
            assert!(said.contains(word), "{word}: {said}");
        }
        assert!(!said.contains("DeepSeek") && !said.contains("Slack") && !said.contains("exec"), "{said}");
    }

    /// nanobot keeps its presets at the top of the file, older versions in
    /// `agents.defaults`.
    #[test]
    fn nanobots_models_come_over_wherever_they_stand() {
        let presets = json!({ "primary": { "provider": "openrouter", "model": "anthropic/claude-opus-4.5", "maxTokens": "auto", "contextWindowTokens": 65536 }, "local": { "model": "qwen3" } });
        let providers = json!({ "openrouter": { "apiKey": "sk-or-x" } });
        let own = json!({ "agents": { "defaults": { "modelPreset": "mine", "modelPresets": { "mine": { "model": "gpt-5-mini", "provider": "openai" } } } }, "providers": { "openai": { "apiKey": "sk-mine" } } });
        for theirs in [
            json!({ "providers": providers, "modelPresets": presets, "agents": { "defaults": { "modelPreset": "primary" } } }),
            json!({ "providers": providers, "model_presets": presets, "agents": { "defaults": { "modelPreset": "primary" } } }),
            json!({ "providers": providers, "agents": { "defaults": { "modelPreset": "primary", "modelPresets": presets } } }),
        ] {
            let (out, replaced) = imported(theirs, own.clone());
            assert_eq!(main_model(&out).as_deref(), Some("primary"));
            let rt = resolve_model_runtime(&out, None);
            assert_eq!((rt.provider_name.as_str(), rt.model.as_str(), rt.context_window_tokens), ("openrouter", "anthropic/claude-opus-4.5", 65536));
            let d = &out.agents.defaults;
            assert_eq!((d.model_presets["local"].provider.as_str(), d.model.as_str(), d.model_presets.len()), ("auto", "anthropic/claude-opus-4.5", 3));
            assert_eq!(replaced.len(), 1, "the main model: {replaced:?}");
        }
        // It names a main model that is nowhere, or none: the one here stays, and
        // the model nanobot runs on is one more to pick.
        for name in [json!("gone"), Value::Null] {
            let (out, replaced) = imported(json!({ "providers": providers, "agents": { "defaults": { "model": "anthropic/claude-opus-4.5", "modelPreset": name } } }), own.clone());
            assert_eq!((main_model(&out).as_deref(), out.agents.defaults.model_presets["mine"].model.as_str()), (Some("mine"), "gpt-5-mini"));
            assert!(find_model_choice(&out, "openrouter/anthropic/claude-opus-4.5").is_some() && replaced.is_empty(), "{replaced:?}");
        }
        // Without a main model here it becomes that one.
        let (out, _) = imported(json!({ "providers": providers, "agents": { "defaults": { "model": "anthropic/claude-opus-4.5", "provider": "auto" } } }), json!({}));
        assert_eq!((main_model(&out).is_some(), resolve_model_runtime(&out, None).provider_name.as_str()), (true, "openrouter"));
        // A file that names no model at all brings none.
        let (out, _) = imported(json!({ "providers": providers }), own);
        assert_eq!((main_model(&out).as_deref(), out.agents.defaults.model_presets.len()), (Some("mine"), 1));
    }
}
