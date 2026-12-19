//! Starts the background services on a dedicated Tokio runtime.

use std::sync::Arc;

use crate::config::{load_config, sessions_db_path};
use crate::db::DbStore;
use crate::state::AppState;

pub struct Runtime {
    pub state: Arc<AppState>,
    pub rt: tokio::runtime::Runtime,
}

impl Runtime {
    /// Loads config and the session database, then starts cron, the dream
    /// scheduler, MCP servers and enabled chat channels.
    pub fn start() -> Result<Self, String> {
        let cfg = load_config();
        let db = DbStore::open(&sessions_db_path()).map_err(|e| format!("Cannot open session database: {e}"))?;
        let state = AppState::new(cfg, db);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("punibot-rt")
            .build()
            .map_err(|e| format!("Cannot start async runtime: {e}"))?;
        let st = state.clone();
        rt.spawn(async move {
            let chats = st.db.lock().unwrap().list_keys();
            tokio::task::spawn_blocking(move || {
                crate::tools::output::sweep();
                if let Ok(chats) = chats {
                    crate::coding::checkpoint::sweep(&chats);
                }
            });
            crate::coding::cli_agents::warm_up();
            crate::cron_jobs::spawn_cron_loop(st.clone());
            crate::memory::spawn_dream_scheduler(st.clone());
            crate::automation::spawn_heartbeat(st.clone());
            crate::automation::spawn_trigger_queue(st.clone());
            tokio::spawn(crate::session_search::fill_index(st.clone()));
            crate::coding::foreign::spawn_sync_loop(st.clone());
            let cfg = st.config.read().await.clone();
            st.channels.sync_all(&st, &cfg).await;
            st.mcp.sync_from_config(&st.http, &cfg).await;
            crate::gemini_api::sync(&st).await;
            crate::island::sync(&st).await;
            // Reconnect MCP servers that dropped or failed, with backoff.
            let mcp = st.mcp.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
                loop {
                    tick.tick().await;
                    mcp.maintain().await;
                }
            });
        });
        Ok(Self { state, rt })
    }

    /// Runs a future on the runtime from a non-async (UI) thread without waiting for it.
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.rt.spawn(fut);
    }

    /// Runs a future to completion. Only call this for quick operations.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.rt.block_on(fut)
    }
}
