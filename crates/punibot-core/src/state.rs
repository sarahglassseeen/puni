use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, RwLock};

use crate::channels::ChannelManager;
use crate::config::Config;
use crate::db::DbStore;
use crate::events::BusEvent;
use crate::exec_sessions::ExecSessionManager;
use crate::mcp::McpRuntimeManager;
use crate::subagents::SubagentManager;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceScope {
    pub project_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub access_mode: String, // "restricted" | "full"
    pub restrict_to_workspace: bool,
}

impl WorkspaceScope {
    pub fn from_default(cfg: &Config) -> Self {
        let restrict = cfg.tools.restrict_to_workspace;
        Self::new(&cfg.agents.defaults.workspace, restrict)
    }

    pub fn new(project_path: &str, restrict: bool) -> Self {
        let project_name = PathBuf::from(project_path)
            .file_name()
            .map(|s| s.to_string_lossy().to_string());
        Self {
            project_path: project_path.to_string(),
            project_name,
            access_mode: if restrict { "restricted" } else { "full" }.to_string(),
            restrict_to_workspace: restrict,
        }
    }

    pub fn to_payload(&self) -> Value {
        let mode_label = if self.restrict_to_workspace { "Restricted" } else { "Full Access" };
        serde_json::json!({
            "project_path": self.project_path,
            "project_name": self.project_name,
            "access_mode": self.access_mode,
            "restrict_to_workspace": self.restrict_to_workspace,
            "sandbox_status": {
                "restrict_to_workspace": self.restrict_to_workspace,
                "workspace_root": self.project_path,
                "level": if self.restrict_to_workspace { "application" } else { "off" },
                "enforced": self.restrict_to_workspace,
                "provider": "punibot-rust",
                "provider_label": "Workspace Boundary",
                "summary": format!("{mode_label} ({})", self.project_path),
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct ActiveTurn {
    pub turn_id: String,
    pub started_at: f64,
    pub cancel: tokio::sync::watch::Sender<bool>,
}

/// A chat that is never written to the session database.
#[derive(Debug, Clone)]
pub struct TemporaryChat {
    pub scope: WorkspaceScope,
    pub model_messages: Vec<crate::db::StoredMessage>,
    /// The checkpoint of its older part (stored chats keep it in their metadata).
    pub archive: crate::context::Archive,
    pub thread_events: Vec<Value>,
}

pub struct AppState {
    pub config: RwLock<Config>,
    pub db: Mutex<DbStore>,
    pub http: reqwest::Client,
    pub events: broadcast::Sender<BusEvent>,
    pub active_turns: RwLock<HashMap<String, ActiveTurn>>,
    /// Workspace scope chosen for a chat before its first message creates the session.
    pub draft_scopes: RwLock<HashMap<String, WorkspaceScope>>,
    pub temporary_chats: RwLock<HashMap<String, TemporaryChat>>,
    /// Inputs sent to a chat while its turn runs; the turn reads them before its next model call.
    pub pending: Mutex<HashMap<String, Vec<crate::agent::TurnInput>>>,
    /// Woken whenever an input is queued (a finished turn waiting for subagents listens).
    pub pending_notify: tokio::sync::Notify,
    /// Things the model should hear with the next message of a session (by session key).
    pub notes: Mutex<HashMap<String, Vec<String>>>,
    /// What each chat was shown of the memory (by session key).
    pub memory_known: crate::memory::known::Chats,
    /// When the user last wrote something, in any chat (0: not since the start).
    pub last_user_ms: std::sync::atomic::AtomicI64,
    pub model_health: crate::runner::ModelHealth,
    pub exec_sessions: Arc<ExecSessionManager>,
    pub subagents: Arc<SubagentManager>,
    pub mcp: Arc<McpRuntimeManager>,
    pub channels: Arc<ChannelManager>,
}

impl AppState {
    pub fn new(cfg: Config, db: DbStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let (events, _) = broadcast::channel(4096);
        Arc::new(Self {
            config: RwLock::new(cfg),
            db: Mutex::new(db),
            http,
            events,
            active_turns: RwLock::new(HashMap::new()),
            draft_scopes: RwLock::new(HashMap::new()),
            temporary_chats: RwLock::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            pending_notify: tokio::sync::Notify::new(),
            notes: Mutex::new(HashMap::new()),
            memory_known: Default::default(),
            last_user_ms: Default::default(),
            model_health: crate::runner::ModelHealth::default(),
            exec_sessions: Arc::new(ExecSessionManager::new()),
            subagents: Arc::new(SubagentManager::new()),
            mcp: Arc::new(McpRuntimeManager::new()),
            channels: Arc::new(ChannelManager::new()),
        })
    }

    /// Keeps `text` for the model until the next turn of the session starts.
    pub fn add_note(&self, session_key: &str, text: String) {
        let mut g = self.notes.lock().unwrap();
        let list = g.entry(session_key.to_string()).or_default();
        list.push(text);
        if list.len() > 20 {
            list.remove(0);
        }
    }

    pub fn take_notes(&self, session_key: &str) -> Vec<String> {
        self.notes.lock().unwrap().remove(session_key).unwrap_or_default()
    }

    /// The user wrote something just now.
    pub fn user_wrote(&self) {
        self.last_user_ms.store(chrono::Utc::now().timestamp_millis(), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BusEvent> {
        self.events.subscribe()
    }

    /// Publishes an event about one chat. Having no subscriber is not an error.
    pub async fn send_to_chat(&self, chat_id: &str, event: &Value) {
        let _ = self.events.send(BusEvent { chat_id: Some(chat_id.to_string()), payload: event.clone() });
    }

    /// Publishes an app-wide event (session list changed, pairing changed, …).
    pub async fn broadcast_all(&self, event: &Value) {
        let _ = self.events.send(BusEvent { chat_id: None, payload: event.clone() });
    }

    /// Scope used for a chat: temporary chat, then a draft scope, then the stored
    /// session metadata, then the configured default.
    pub async fn resolve_session_scope(&self, session_key: &str, chat_id: &str) -> WorkspaceScope {
        if let Some(temp) = self.temporary_chats.read().await.get(chat_id) {
            return temp.scope.clone();
        }
        if let Some(draft) = self.draft_scopes.read().await.get(chat_id) {
            return draft.clone();
        }
        let meta = self.db.lock().unwrap().get_metadata(session_key);
        if let Some(sc) = meta.get("workspace_scope") {
            if let Ok(parsed) = serde_json::from_value::<WorkspaceScope>(sc.clone()) {
                return parsed;
            }
        }
        let cfg = self.config.read().await;
        WorkspaceScope::from_default(&cfg)
    }
}
