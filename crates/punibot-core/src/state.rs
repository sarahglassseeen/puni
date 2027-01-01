use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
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
    /// Where a new chat works: the folder the user chose for that, else PUNI's
    /// own. (One that is gone, on a drive that is not plugged in, counts as none.)
    pub fn from_default(cfg: &Config) -> Self {
        let chosen = cfg.agents.defaults.project_folder.trim();
        if chosen.is_empty() || !folder_is_there(chosen) {
            return Self::of_home(cfg);
        }
        Self::new(chosen, cfg.tools.restrict_to_workspace)
    }

    /// PUNI's own folder, for work that belongs to no chat (the heartbeat).
    pub fn of_home(cfg: &Config) -> Self {
        Self::new(&cfg.agents.defaults.workspace, cfg.tools.restrict_to_workspace)
    }

    /// Where a chat works that is begun from one with this scope: in the same
    /// folder, unless that one had only what new chats get by themselves: PUNI's
    /// own, or one of `given`, those that were chosen for new chats until now.
    pub fn for_next_chat(&self, cfg: &Config, given: &[String]) -> Self {
        if self.project_path != cfg.agents.defaults.workspace && !given.contains(&self.project_path) {
            return self.clone();
        }
        Self::new(&Self::from_default(cfg).project_path, self.restrict_to_workspace)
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

/// Whether a folder the user chose is there. Asking never takes long: for a
/// server that is off Windows waits half a minute, so the disk is asked on a
/// thread of its own. Until it has answered counts what was found last, and a
/// folder nothing is known of yet counts as there.
pub fn folder_is_there(folder: &str) -> bool {
    ask_disk(folder, Path::is_dir)
}

fn ask_disk(folder: &str, look: fn(&Path) -> bool) -> bool {
    /// By folder: what was found last, and whether a thread is looking now.
    static KNOWN: Mutex<BTreeMap<String, (Option<bool>, bool)>> = Mutex::new(BTreeMap::new());
    let last = {
        let mut known = KNOWN.lock().unwrap();
        let (found, looking) = known.entry(folder.to_string()).or_default();
        let last = found.unwrap_or(true);
        if std::mem::replace(looking, true) {
            return last;
        }
        last
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let path = folder.to_string();
    let started = std::thread::Builder::new().name("puni-folder".into()).spawn(move || {
        let there = look(Path::new(&path));
        KNOWN.lock().unwrap().insert(path, (Some(there), false));
        let _ = tx.send(there);
    });
    if started.is_err() {
        KNOWN.lock().unwrap().remove(folder);
    }
    rx.recv_timeout(std::time::Duration::from_millis(500)).unwrap_or(last)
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
    /// Things the model should hear with the next message of a session (by
    /// session key), and when the work they tell about began (0: not known).
    pub notes: Mutex<HashMap<String, Vec<(String, i64)>>>,
    /// Edited files whose check waits for a command in the background (by
    /// session key).
    pub left_checks: Mutex<HashMap<String, Vec<crate::agent::LeftCheck>>>,
    /// What each chat was shown of the memory (by session key).
    pub memory_known: crate::memory::known::Chats,
    /// Summaries of chats that are being written outside a turn.
    pub summing: crate::context::Summing,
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
            left_checks: Mutex::new(HashMap::new()),
            memory_known: Default::default(),
            summing: Default::default(),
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
        self.add_note_of(session_key, text, 0);
    }

    /// [`AppState::add_note`] about work that began at `began_ms`.
    pub fn add_note_of(&self, session_key: &str, text: String, began_ms: i64) {
        let mut g = self.notes.lock().unwrap();
        let list = g.entry(session_key.to_string()).or_default();
        list.push((text, began_ms));
        if list.len() > 20 {
            list.remove(0);
        }
    }

    /// Forgets the notes about work that began at `at_ms` or later.
    pub fn drop_notes_since(&self, session_key: &str, at_ms: i64) {
        if let Some(list) = self.notes.lock().unwrap().get_mut(session_key) {
            list.retain(|(_, began)| *began < at_ms);
        }
    }

    pub fn take_notes(&self, session_key: &str) -> Vec<String> {
        self.notes.lock().unwrap().remove(session_key).unwrap_or_default().into_iter().map(|(text, _)| text).collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// "Default working folder" in Settings: new chats work in the project, and
    /// what PUNI remembers and has to do stays where it is.
    #[tokio::test]
    async fn the_folder_of_new_chats_is_not_punis_own() {
        let root = std::env::temp_dir().join(format!("puni-folders-{}", uuid::Uuid::new_v4().simple()));
        let (home, project) = (root.join("home"), root.join("dự án"));
        std::fs::create_dir_all(home.join("memory")).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(home.join("memory").join("MEMORY.md"), "- Thích trà\n").unwrap();
        let (own, chosen) = (home.to_string_lossy().to_string(), project.to_string_lossy().to_string());
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = own.clone();
        let hourly = crate::cron_jobs::CronScheduleSpec { kind: "every".into(), at_ms: None, every_ms: Some(3_600_000), expr: None, tz: None, both_days: false };
        crate::cron_jobs::add_job(&cfg, "Thư".into(), "xem thư".into(), hourly, None, false).unwrap();
        let before = WorkspaceScope::from_default(&cfg);
        assert_eq!(before.project_path, own, "nothing was chosen");

        cfg.agents.defaults.project_folder = chosen.clone();
        // As it is written down and read again.
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(saved["agents"]["defaults"]["projectFolder"], serde_json::json!(chosen));
        let cfg = crate::config::config_from_value_lenient(saved).0;
        let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
        for chat in [crate::sessions::new_chat(&state, None).await, crate::sessions::new_temporary_chat(&state).await] {
            assert_eq!(crate::sessions::scope_for(&state, &chat).await.project_path, chosen);
        }
        assert_eq!(crate::cron_jobs::load_jobs(&cfg).len(), 1);
        assert!(crate::memory::prompt_block(Path::new(&cfg.agents.defaults.workspace)).contains("Thích trà"));
        assert_eq!(WorkspaceScope::of_home(&cfg).project_path, own);
        assert_eq!(std::fs::read_dir(&project).unwrap().count(), 0, "nothing of PUNI's own goes into the project");

        // The next chat keeps the folder of the open one, unless that had none.
        let (other, asked) = (WorkspaceScope::new("C:/khác", true), WorkspaceScope::new(&own, !before.restrict_to_workspace));
        assert_eq!(other.for_next_chat(&cfg, &[]), other);
        assert_eq!(asked.for_next_chat(&cfg, &[]), WorkspaceScope::new(&chosen, asked.restrict_to_workspace));
        // A folder that is gone. (A busy disk may take a while to say so.)
        std::fs::remove_dir(&project).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while WorkspaceScope::from_default(&cfg) != before {
            assert!(Instant::now() < until, "the folder is gone");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The folder of new chats is on a server that is off: the window asks at
    /// the start and with every new chat, and must not stand still for it.
    #[test]
    fn a_folder_that_does_not_answer_keeps_nobody_waiting() {
        static ANSWERS: AtomicBool = AtomicBool::new(false);
        fn off(_: &Path) -> bool {
            let since = Instant::now();
            while !ANSWERS.load(Ordering::SeqCst) && since.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }
        let share = format!(r"\\puni-{}\du-an", uuid::Uuid::new_v4().simple());
        let since = Instant::now();
        assert!(ask_disk(&share, off) && ask_disk(&share, off), "nothing is known of it yet");
        assert!(since.elapsed() < Duration::from_secs(10), "{:?}", since.elapsed());
        // Once Windows has given up it is known, also while it is asked again.
        ANSWERS.store(true, Ordering::SeqCst);
        while ask_disk(&share, off) {
            assert!(since.elapsed() < Duration::from_secs(40));
            std::thread::sleep(Duration::from_millis(10));
        }
        ANSWERS.store(false, Ordering::SeqCst);
        assert!(!ask_disk(&share, off));
        ANSWERS.store(true, Ordering::SeqCst);
    }
}
