//! PUNI Remote LAN server: self-signed ECDSA P-256 TLS, UDP discovery,
//! pairing/token auth, REST API, and multiplexed WebSocket event stream.

pub mod auth;
pub mod discovery;
pub mod firewall;
pub mod server;
pub mod tls;
pub mod ws;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::config::Config;
use crate::state::AppState;

pub use auth::{DeviceInfo, PairingCode, Revocation};
pub use discovery::lan_ipv4s;
pub use firewall::{close_firewall, firewall_status, open_firewall, FirewallState};
use ws::Ending;

pub const DEFAULT_PORT: u16 = 18765;

/// User-configured settings stored in `config.json` under `remote`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub port: u16,
    pub discoverable: bool,
    pub device_name: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_PORT,
            discoverable: true,
            device_name: String::new(),
        }
    }
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Self {
        let mut s = Self::default();
        let Some(obj) = cfg.extra.get("remote").and_then(Value::as_object) else {
            return s;
        };
        if let Some(v) = obj.get("enabled").and_then(Value::as_bool) {
            s.enabled = v;
        }
        if let Some(v) = obj.get("port").and_then(Value::as_u64) {
            if let Ok(p) = u16::try_from(v) {
                s.port = p;
            }
        }
        if let Some(v) = obj.get("discoverable").and_then(Value::as_bool) {
            s.discoverable = v;
        }
        if let Some(v) = obj.get("deviceName").and_then(Value::as_str) {
            s.device_name = v.trim().to_string();
        }
        s
    }

    pub fn write(&self, cfg: &mut Config) {
        let mut o = cfg
            .extra
            .get("remote")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        o.insert("enabled".into(), json!(self.enabled));
        o.insert("port".into(), json!(self.port));
        o.insert("discoverable".into(), json!(self.discoverable));
        o.insert("deviceName".into(), json!(self.device_name.trim()));
        cfg.extra.insert("remote".into(), Value::Object(o));
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub running: bool,
    pub port: u16,
    pub lan_ips: Vec<String>,
    pub fingerprint: String,
    pub server_id: String,
    pub server_name: String,
    pub connected_device_ids: Vec<String>,
    pub error: Option<String>,
}

/// What the chat header shows of PUNI Remote. It is drawn again and again:
/// nothing here lists network adapters or reads a file (see [`status`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Badge {
    pub running: bool,
    /// Phones that are connected.
    pub connected: usize,
    pub error: bool,
}

struct RunningServer {
    requested_port: u16,
    actual_port: u16,
    server_id: String,
    fingerprint: String,
    server_name: Arc<RwLock<String>>,
    discoverable: Arc<AtomicBool>,
    shutdown: watch::Sender<bool>,
    /// Tells the open sockets why it ends.
    ending: watch::Sender<Ending>,
    tasks: Vec<JoinHandle<()>>,
}

static AUTH: LazyLock<Arc<auth::AuthStore>> = LazyLock::new(|| Arc::new(auth::AuthStore::new()));
static CONNS: LazyLock<Arc<ws::Connections>> = LazyLock::new(|| Arc::new(ws::Connections::new()));
static STATUS: LazyLock<Mutex<Status>> = LazyLock::new(Default::default);
static RUNNING: LazyLock<Mutex<Option<RunningServer>>> = LazyLock::new(Default::default);
static SYNC_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));

/// The addresses of this PC as they were last read, and when.
static ADDRESSES: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
const ADDRESSES_KEPT: Duration = Duration::from_secs(10);

/// The addresses of this PC. Windows takes a while to list them, and this is
/// asked in every frame of the Remote page and by everybody who looks for PUNI.
pub(crate) fn addresses() -> Vec<String> {
    let mut kept = ADDRESSES.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, ips)) = kept.as_ref().filter(|(at, _)| at.elapsed() < ADDRESSES_KEPT) {
        return ips.clone();
    }
    let ips = lan_ipv4s();
    *kept = Some((Instant::now(), ips.clone()));
    ips
}

/// The network may have changed: the addresses are read anew when they are
/// needed next.
pub fn refresh_addresses() {
    *ADDRESSES.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

fn default_pc_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "PUNI PC".to_string())
}

fn effective_device_name(settings: &Settings) -> String {
    let trimmed = settings.device_name.trim();
    if trimmed.is_empty() {
        default_pc_name()
    } else {
        trimmed.to_string()
    }
}

pub fn build_pairing_uri(
    server_id: &str,
    name: &str,
    port: u16,
    ips: &[String],
    fingerprint: &str,
    code: &str,
) -> String {
    format!(
        "puni://pair?v=1&sid={}&n={}&p={port}&h={}&fp={}&c={}",
        server_id,
        urlencoding::encode(name),
        ips.join(","),
        fingerprint,
        code
    )
}

/// Stops listening. The sockets that are open wait to hear why: from the sender
/// this returns (see [`Ending`]).
async fn stop_listening() -> Option<watch::Sender<Ending>> {
    let running = RUNNING.lock().unwrap_or_else(|p| p.into_inner()).take()?;
    let _ = running.shutdown.send(true);
    for task in running.tasks {
        task.abort();
        let _ = task.await;
    }
    Some(running.ending)
}

async fn stop_running(why: Ending) {
    if let Some(sockets) = stop_listening().await {
        sockets.send_replace(why);
    }
}

async fn start_locked(state: &Arc<AppState>, settings: &Settings) {
    let server_name_str = effective_device_name(settings);
    // Fast path: already running with the same requested port.
    let updated_in_place = {
        let guard = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = guard.as_ref().filter(|r| r.requested_port == settings.port) {
            r.discoverable.store(settings.discoverable, Ordering::Relaxed);
            if let Ok(mut n) = r.server_name.write() {
                *n = server_name_str.clone();
            }
            let mut st = STATUS.lock().unwrap_or_else(|p| p.into_inner());
            st.server_name = server_name_str.clone();
            st.error = None;
            true
        } else {
            false
        }
    };
    if updated_in_place {
        state.broadcast_all(&json!({ "event": "remote_changed" })).await;
        return;
    }

    let old = stop_listening().await;
    listen(state, settings, server_name_str).await;
    if let Some(sockets) = old {
        let (running, port) = {
            let st = STATUS.lock().unwrap_or_else(|p| p.into_inner());
            (st.running, st.port)
        };
        sockets.send_replace(if running { Ending::Moved(port) } else { Ending::Closed });
    }
}

/// Starts the server; how that went is in [`STATUS`].
async fn listen(state: &Arc<AppState>, settings: &Settings, server_name_str: String) {
    let identity = match tls::load_or_create() {
        Ok(id) => id,
        Err(e) => {
            *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Status {
                running: false,
                port: settings.port,
                lan_ips: lan_ipv4s(),
                server_name: server_name_str,
                error: Some(e),
                ..Default::default()
            };
            state.broadcast_all(&json!({ "event": "remote_changed" })).await;
            return;
        }
    };

    let tls_cfg = match tls::build_server_config(&identity) {
        Ok(c) => c,
        Err(e) => {
            *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Status {
                running: false,
                port: settings.port,
                lan_ips: lan_ipv4s(),
                fingerprint: identity.fingerprint,
                server_id: identity.server_id,
                server_name: server_name_str,
                error: Some(e),
                ..Default::default()
            };
            state.broadcast_all(&json!({ "event": "remote_changed" })).await;
            return;
        }
    };

    let tcp_listener = match TcpListener::bind(("0.0.0.0", settings.port)).await {
        Ok(l) => l,
        Err(e) => {
            *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Status {
                running: false,
                port: settings.port,
                lan_ips: lan_ipv4s(),
                fingerprint: identity.fingerprint,
                server_id: identity.server_id,
                server_name: server_name_str,
                error: Some(format!("cannot bind TCP port {}: {e}", settings.port)),
                ..Default::default()
            };
            state.broadcast_all(&json!({ "event": "remote_changed" })).await;
            return;
        }
    };
    let actual_port = match tcp_listener.local_addr() {
        Ok(a) => a.port(),
        Err(_) => settings.port,
    };

    let udp_res = UdpSocket::bind(("0.0.0.0", actual_port)).await;
    let udp_warning = udp_res
        .as_ref()
        .err()
        .map(|e| format!("UDP discovery unavailable on port {actual_port}: {e}"));

    let (shutdown_tx, shutdown_rx_http) = watch::channel(false);
    let mut shutdown_rx_udp = shutdown_tx.subscribe();
    let (ending_tx, ending_rx) = watch::channel(Ending::No);
    let server_name_arc = Arc::new(RwLock::new(server_name_str.clone()));
    let discoverable_arc = Arc::new(AtomicBool::new(settings.discoverable));

    let ctx = Arc::new(server::ServerCtx {
        state: state.clone(),
        auth: AUTH.clone(),
        conns: CONNS.clone(),
        server_id: identity.server_id.clone(),
        server_name: server_name_arc.clone(),
        ending: ending_rx,
    });

    let mut tasks = Vec::new();
    let acceptor = TlsAcceptor::from(tls_cfg);
    let mut rx_http = shutdown_rx_http;
    tasks.push(tokio::spawn(server::serve_tls(
        tcp_listener,
        acceptor,
        ctx,
        async move {
            while !*rx_http.borrow() {
                if rx_http.changed().await.is_err() {
                    break;
                }
            }
        },
    )));

    if let Ok(udp_socket) = udp_res {
        tasks.push(tokio::spawn(discovery::serve_discovery(
            udp_socket,
            actual_port,
            identity.server_id.clone(),
            server_name_arc.clone(),
            identity.fingerprint.clone(),
            discoverable_arc.clone(),
            async move {
                while !*shutdown_rx_udp.borrow() {
                    if shutdown_rx_udp.changed().await.is_err() {
                        break;
                    }
                }
            },
        )));
    }

    *RUNNING.lock().unwrap_or_else(|p| p.into_inner()) = Some(RunningServer {
        requested_port: settings.port,
        actual_port,
        server_id: identity.server_id.clone(),
        fingerprint: identity.fingerprint.clone(),
        server_name: server_name_arc,
        discoverable: discoverable_arc,
        shutdown: shutdown_tx,
        ending: ending_tx,
        tasks,
    });

    *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Status {
        running: true,
        port: actual_port,
        lan_ips: lan_ipv4s(),
        fingerprint: identity.fingerprint,
        server_id: identity.server_id,
        server_name: server_name_str,
        connected_device_ids: CONNS.connected_device_ids(),
        error: udp_warning,
    };
    state.broadcast_all(&json!({ "event": "remote_changed" })).await;
}

/// Applies the current `config.json` `remote` settings: starts, updates, or stops
/// the HTTPS/WSS/UDP remote server and ensures the live-stream tracker is running.
pub async fn sync(state: &Arc<AppState>) {
    ws::ensure_live_stream_tracker(state);
    let _sync_guard = SYNC_LOCK.lock().await;
    let settings = {
        let cfg = state.config.read().await;
        Settings::from_config(&cfg)
    };
    if !settings.enabled {
        stop_running(Ending::Closed).await;
        AUTH.clear_pairing_code();
        let name = effective_device_name(&settings);
        *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Status {
            running: false,
            port: settings.port,
            lan_ips: lan_ipv4s(),
            server_name: name,
            ..Default::default()
        };
        state.broadcast_all(&json!({ "event": "remote_changed" })).await;
        return;
    }
    start_locked(state, &settings).await;
}

/// Snapshot of the current server status with the LAN IPv4s of the last ten
/// seconds (see [`refresh_addresses`]) and connected device ids.
pub fn status() -> Status {
    let mut st = STATUS.lock().unwrap_or_else(|p| p.into_inner()).clone();
    st.lan_ips = addresses();
    st.connected_device_ids = CONNS.connected_device_ids();
    st
}

pub fn badge() -> Badge {
    let (running, error) = {
        let st = STATUS.lock().unwrap_or_else(|p| p.into_inner());
        (st.running, st.error.is_some())
    };
    Badge { running, connected: CONNS.connected(), error }
}

/// Paired devices with live online state.
pub fn devices() -> Vec<DeviceInfo> {
    let online = CONNS.connected_device_ids();
    AUTH.list_devices(&online)
}

/// Whether the list of phones on the disk is behind: a phone that was locked out
/// would get back in after a restart.
pub fn devices_unsaved() -> bool {
    AUTH.is_unsaved()
}

/// Tries to write that list until it works. (Nobody may be looking at the page,
/// and the phone may never come back.)
pub(crate) fn keep_saving() {
    static TRYING: AtomicBool = AtomicBool::new(false);
    if !AUTH.is_unsaved() || TRYING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        while AUTH.is_unsaved() {
            std::thread::sleep(auth::WRITE_AGAIN);
            AUTH.save_again();
        }
        TRYING.store(false, Ordering::SeqCst);
    });
}

/// Revokes a paired device, disconnects its active WebSockets (after sending `revoked`),
/// and emits `remote_changed`.
pub fn revoke_device(state: &AppState, id: &str) -> Revocation {
    let removed = AUTH.revoke_device(id);
    keep_saving();
    if removed != Revocation::Unknown {
        CONNS.revoke_device(id);
        let _ = state.events.send(crate::events::BusEvent {
            chat_id: None,
            payload: json!({ "event": "remote_changed" }),
        });
    }
    removed
}

fn current_pairing_meta() -> Option<(String, String, u16, String)> {
    let guard = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
    let r = guard.as_ref()?;
    let name = r.server_name.read().map(|g| g.clone()).unwrap_or_default();
    Some((r.server_id.clone(), name, r.actual_port, r.fingerprint.clone()))
}

/// Returns the active pairing code if unexpired and unused, otherwise generates a new one.
/// Returns `None` if the remote server is not currently running.
pub fn ensure_pairing_code() -> Option<PairingCode> {
    let (sid, name, port, fp) = current_pairing_meta()?;
    if !AUTH.has_pairing_code() {
        refresh_addresses();
    }
    let ips = addresses();
    Some(AUTH.ensure_pairing_code(|code| build_pairing_uri(&sid, &name, port, &ips, &fp, code)))
}

/// Replaces any active pairing code with a brand new one.
/// Returns `None` if the remote server is not currently running.
pub fn regenerate_pairing_code() -> Option<PairingCode> {
    let (sid, name, port, fp) = current_pairing_meta()?;
    refresh_addresses();
    let ips = addresses();
    Some(AUTH.regenerate_pairing_code(|code| build_pairing_uri(&sid, &name, port, &ips, &fp, code)))
}

/// Regenerates the TLS certificate, clears all paired devices, disconnects active
/// WebSockets, and restarts the server if enabled.
pub async fn regenerate_cert(state: &Arc<AppState>) -> Result<(), String> {
    ws::ensure_live_stream_tracker(state);
    let _sync_guard = SYNC_LOCK.lock().await;
    let id = tls::regenerate()?;
    // A phone that is connected hears why; later it would only see a certificate
    // that is not the one it knows.
    stop_running(Ending::Revoked).await;
    let cleared = AUTH.clear_all_devices();
    keep_saving();
    let settings = {
        let cfg = state.config.read().await;
        Settings::from_config(&cfg)
    };
    if settings.enabled {
        start_locked(state, &settings).await;
    } else {
        *STATUS.lock().unwrap_or_else(|p| p.into_inner()) = Status {
            running: false,
            port: settings.port,
            lan_ips: lan_ipv4s(),
            fingerprint: id.fingerprint,
            server_id: id.server_id,
            server_name: effective_device_name(&settings),
            ..Default::default()
        };
        state.broadcast_all(&json!({ "event": "remote_changed" })).await;
    }
    cleared.map_err(|e| say!(
        "The certificate is new and every phone has to pair again, but the empty list of phones could not be saved ({e}). PUNI tries again by itself.",
        "Đã tạo chứng chỉ mới và mọi điện thoại phải ghép đôi lại, nhưng chưa ghi được danh sách điện thoại trống ({e}). PUNI sẽ tự thử lại."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_camel_case_in_config_extra() {
        let mut cfg = Config::default();
        let def = Settings::from_config(&cfg);
        assert!(!def.enabled);
        assert_eq!(def.port, DEFAULT_PORT);
        assert!(def.discoverable);
        assert!(def.device_name.is_empty());

        let s = Settings {
            enabled: true,
            port: 19999,
            discoverable: false,
            device_name: "Quynh Desktop".into(),
        };
        s.write(&mut cfg);
        assert_eq!(cfg.extra["remote"]["deviceName"], json!("Quynh Desktop"));
        assert_eq!(cfg.extra["remote"]["enabled"], json!(true));
        assert_eq!(cfg.extra["remote"]["port"], json!(19999));
        assert_eq!(cfg.extra["remote"]["discoverable"], json!(false));
        assert_eq!(Settings::from_config(&cfg), s);
    }

    #[test]
    fn the_adapters_are_not_listed_for_every_look() {
        *ADDRESSES.lock().unwrap() = Some((Instant::now(), vec!["not an address".to_string()]));
        for _ in 0..3 {
            assert_eq!(status().lan_ips, ["not an address"]);
        }
        // The header does not ask for them at all: it would wait here for ever.
        {
            let _busy = ADDRESSES.lock().unwrap();
            let now = badge();
            assert_eq!(now.connected, CONNS.connected_device_ids().len());
        }
        refresh_addresses();
        assert_ne!(status().lan_ips, ["not an address"]);
    }

    #[test]
    fn pairing_uri_matches_wire_protocol_v1() {
        let uri = build_pairing_uri(
            "abc-123",
            "My PC & Home",
            18765,
            &["192.168.1.5".into(), "10.0.0.3".into()],
            "deadbeef",
            "CODE123",
        );
        assert_eq!(
            uri,
            "puni://pair?v=1&sid=abc-123&n=My%20PC%20%26%20Home&p=18765&h=192.168.1.5,10.0.0.3&fp=deadbeef&c=CODE123"
        );
    }
}
