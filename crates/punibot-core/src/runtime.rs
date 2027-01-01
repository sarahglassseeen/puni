//! Starts the background services on a dedicated Tokio runtime, and ends them.

use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{load_config, sessions_db_path};
use crate::db::DbStore;
use crate::state::AppState;

/// How long an MCP server has to end by itself once its input is closed.
const GRACE: Duration = Duration::from_secs(2);
/// How long the window waits for the end of all that works behind it.
const PATIENCE: Duration = Duration::from_secs(3);
/// How long after "Quit" PUNI is gone at the latest.
const LAST: Duration = Duration::from_secs(15);

/// Hangs up when all is done that a closed window has left behind.
static REST: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

pub struct Runtime {
    pub state: Arc<AppState>,
    /// There until this is dropped.
    rt: Option<tokio::runtime::Runtime>,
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
                crate::rules::net::put_back_left();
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
            // A server that has to be fetched first takes a minute and more: the
            // others do not wait for it.
            let (mcp, http) = (st.mcp.clone(), st.http.clone());
            tokio::spawn(async move {
                mcp.sync_from_config(&http, &cfg).await;
                // Reconnect those that dropped or failed, with backoff.
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
                loop {
                    tick.tick().await;
                    mcp.maintain().await;
                }
            });
            crate::gemini_api::sync(&st).await;
            crate::island::sync(&st).await;
            crate::remote::sync(&st).await;
        });
        Ok(Self { state, rt: Some(rt) })
    }

    /// `state` with nothing that runs behind it, for the tests of the window.
    #[doc(hidden)]
    pub fn of(state: Arc<AppState>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("a runtime");
        Self { state, rt: Some(rt) }
    }

    fn rt(&self) -> &tokio::runtime::Runtime {
        self.rt.as_ref().expect("only its end takes it")
    }

    /// Runs a future on the runtime from a non-async (UI) thread without waiting for it.
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.rt().spawn(fut);
    }

    /// Runs a future to completion. Only call this for quick operations.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.rt().block_on(fut)
    }
}

impl Drop for Runtime {
    /// PUNI ends. Its tasks are dropped at once: the programs they ran end with
    /// them, and files a command changed against a rule are put back. But Tokio
    /// then waits for every thread that still reads what a program prints, for ever
    /// when that one stays. So this is left to a thread of its own, and the window
    /// waits [`PATIENCE`] at most.
    fn drop(&mut self) {
        let Some(rt) = self.rt.take() else { return };
        let (began, state) = (Instant::now(), self.state.clone());
        let ((ended, end), (done, rest)) = (mpsc::channel::<()>(), mpsc::channel::<()>());
        let _ = std::thread::Builder::new().name("puni-end".into()).spawn(move || {
            rt.shutdown_timeout(LAST);
            drop(ended);
            // Commands in the background are let go of with the last hold on `state`,
            // and what they did is put right then: not while the window waits.
            let until = Instant::now() + Duration::from_secs(1);
            while Arc::strong_count(&state) > 1 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(state);
            drop(done);
        });
        self.state.mcp.end(began + GRACE);
        let _ = end.recv_timeout(PATIENCE.saturating_sub(began.elapsed()));
        *REST.lock().unwrap_or_else(|p| p.into_inner()) = Some(rest);
    }
}

/// The window is gone. Waits for what [`Runtime`]'s end still has to do.
pub fn finish() {
    let rest = REST.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(rest) = rest {
        let _ = rest.recv_timeout(LAST);
    }
}

/// The user quits: from now on PUNI ends, whatever holds it up (a window of the
/// island that does not answer, a driver). Chats and settings are on the disk by
/// then, and files that are not put back yet are at the next start.
pub fn must_end() {
    let _ = std::thread::Builder::new().name("puni-last".into()).spawn(|| {
        std::thread::sleep(LAST);
        crate::proc::end_self();
    });
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A small MCP server that answers every request until its input is closed. It
    /// says its process id for its version.
    const SERVER: &str = "while ($null -ne ($l = [Console]::In.ReadLine())) { $m = $l | ConvertFrom-Json; if ($null -ne $m.id) { [Console]::Out.WriteLine((@{ jsonrpc = '2.0'; id = $m.id; result = @{ protocolVersion = '2025-06-18'; capabilities = @{}; serverInfo = @{ name = 'x'; version = [string]$PID }; tools = @() } } | ConvertTo-Json -Compress -Depth 5)) } }; ";

    fn folder() -> PathBuf {
        let root = std::env::temp_dir().join(format!("puni-quit-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// PUNI with such servers, each with what it does once its input is closed.
    fn running(root: &Path, servers: &[(&str, String)]) -> Runtime {
        let mut cfg = crate::config::Config::default();
        cfg.agents.defaults.workspace = root.to_string_lossy().into_owned();
        for (name, then) in servers {
            let server = serde_json::json!({ "command": "powershell", "args": ["-NoProfile", "-NonInteractive", "-Command", format!("{SERVER}{then}")] });
            cfg.tools.mcp_servers.insert(name.to_string(), server);
        }
        let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let runtime = Runtime { state, rt: Some(rt) };
        runtime.block_on(runtime.state.mcp.sync_from_config(&runtime.state.http, &cfg));
        runtime
    }

    fn has_ended(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            let ended = process.is_null() || WaitForSingleObject(process, 5_000) == WAIT_OBJECT_0;
            if !process.is_null() {
                CloseHandle(process);
            }
            ended
        }
    }

    /// One server ends with its input, after a last piece of work. Another has a
    /// timer that keeps it, and a thread of the runtime reads what never comes.
    #[test]
    fn the_window_waits_for_nobody_for_long() {
        let root = folder();
        let bye = root.join("bye.txt");
        let servers = [("ends", format!("Start-Sleep -Milliseconds 200; [IO.File]::WriteAllText('{}', 'x')", bye.display())), ("stays", "Start-Sleep -Seconds 120".to_string())];
        let runtime = running(&root, &servers);
        let its = runtime.block_on(runtime.state.mcp.snapshot());
        assert!(its.len() == 2 && its.iter().all(|s| s.status == crate::mcp::ServerStatus::Connected), "{its:?}");
        let pid = |s: &crate::mcp::ServerView| s.server_info.split_whitespace().last().unwrap().parse::<u32>().unwrap();
        let (ends, stays) = (pid(&its[0]), pid(&its[1]));
        let ((free, held), (reads, begun)) = (mpsc::channel::<()>(), mpsc::channel::<()>());
        runtime.rt().spawn_blocking(move || {
            let _ = reads.send(());
            let _ = held.recv();
        });
        begun.recv().unwrap();

        // The app holds the state longer than the runtime.
        let state = runtime.state.clone();
        let began = Instant::now();
        drop(runtime);
        let took = began.elapsed();
        assert!(took >= GRACE && took < Duration::from_secs(10), "{took:?}");
        assert!(has_ended(stays) && has_ended(ends));
        assert!(bye.is_file(), "it had no time to end by itself");
        drop(free);
        drop(state);
        finish();
        assert!(began.elapsed() < LAST, "{:?}", began.elapsed());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// As the net around a command does, see `rules::net`.
    #[test]
    fn what_a_task_puts_right_at_its_end_is_done() {
        struct PutsRight(Arc<AtomicBool>);
        impl Drop for PutsRight {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(300));
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let root = folder();
        let runtime = running(&root, &[]);
        let done = Arc::new(AtomicBool::new(false));
        let last = PutsRight(done.clone());
        runtime.spawn(async move {
            let _last = last;
            std::future::pending::<()>().await;
        });
        let began = Instant::now();
        drop(runtime);
        // And with nothing left to wait for, nobody waits.
        assert!(done.load(Ordering::SeqCst) && began.elapsed() < PATIENCE, "{:?}", began.elapsed());
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Brings the chat channels and the MCP servers in line with the settings, after they
/// were read again (`/restart`) or imported. The channels first: a server that has to be
/// fetched takes a minute and more. And both go by the settings of their moment, for
/// an older copy would take back what is saved meanwhile.
pub async fn sync_channels_and_mcp(state: &Arc<AppState>) {
    loop {
        let cfg = state.config.read().await.clone();
        state.channels.sync_all(state, &cfg).await;
        // (Those that have to end first take seconds, too.)
        if state.config.read().await.channels == cfg.channels {
            break;
        }
    }
    let cfg = state.config.read().await.clone();
    state.mcp.sync_from_config(&state.http, &cfg).await;
}

/// Starts, stops or changes the servers of PUNI's own as the settings say now.
/// PUNI may have started without a readable config.json, with all of them
/// switched off. (On its own: `/restart` may have come through one of them.)
pub(crate) fn sync_servers(state: &Arc<AppState>) {
    let st = state.clone();
    tokio::spawn(async move {
        crate::gemini_api::sync(&st).await;
        // A test program cannot be started as the island.
        if crate::config::runs_as_app() {
            crate::island::sync(&st).await;
        }
        crate::remote::sync(&st).await;
    });
}
