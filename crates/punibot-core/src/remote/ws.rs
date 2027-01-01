//! WebSocket multiplexing helper, live connection registry, and per-chat live stream tracker.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{Sink, SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::server::TlsStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use crate::events::{AgentEvent, BusEvent};
use crate::state::AppState;

use super::auth::AuthStore;

/// Async stream wrapper that replays already-read HTTP head bytes before reading from `inner`.
pub struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self { prefix, pos: 0, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let avail = &self.prefix[self.pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Debug, Clone)]
pub enum WsMsg {
    Revoke,
}

/// Why a server ends, for the sockets that are open then. A phone that hears
/// "revoked" deletes its pairing, so it is said only when that is so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// It does not: the server runs.
    No,
    /// Switched off. The phone tries again later.
    Closed,
    /// It listens on this port now. (The phone would search on the old one.)
    Moved(u16),
    /// All phones have to pair again.
    Revoked,
}

/// How long a phone may take to accept a message. One that has gone to sleep
/// with its connection open takes none, and connects again when it wakes up.
const SEND_WAIT: Duration = Duration::from_secs(15);

async fn send<S: Sink<Message> + Unpin>(ws_tx: &mut S, message: Message) -> bool {
    matches!(tokio::time::timeout(SEND_WAIT, ws_tx.send(message)).await, Ok(Ok(())))
}

/// Tells a phone why its socket ends, and ends it.
async fn say_goodbye<S: Sink<Message> + Unpin>(ws_tx: &mut S, why: Ending) {
    let (said, code, reason) = match why {
        Ending::Revoked => (Some(json!({ "type": "revoked" })), CloseCode::Policy, "revoked"),
        Ending::Moved(port) => (Some(json!({ "type": "moved", "port": port })), CloseCode::Away, "moved"),
        Ending::Closed | Ending::No => (None, CloseCode::Away, "closing"),
    };
    if let Some(said) = said {
        if !send(ws_tx, Message::Text(said.to_string().into())).await {
            return;
        }
    }
    let _ = send(ws_tx, Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
}

#[derive(Default)]
pub struct Connections {
    next_id: AtomicU64,
    by_device: Mutex<HashMap<String, Vec<(u64, mpsc::UnboundedSender<WsMsg>)>>>,
}

impl Connections {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, device_id: &str) -> (u64, mpsc::UnboundedReceiver<WsMsg>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.by_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(device_id.to_string())
            .or_default()
            .push((id, tx));
        (id, rx)
    }

    pub fn unregister(&self, device_id: &str, conn_id: u64) {
        let mut guard = self.by_device.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(list) = guard.get_mut(device_id) {
            list.retain(|(id, _)| *id != conn_id);
            if list.is_empty() {
                guard.remove(device_id);
            }
        }
    }

    pub fn revoke_device(&self, device_id: &str) {
        let guard = self.by_device.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(list) = guard.get(device_id) {
            for (_, tx) in list {
                let _ = tx.send(WsMsg::Revoke);
            }
        }
    }

    /// How many phones are connected.
    pub fn connected(&self) -> usize {
        self.by_device.lock().unwrap_or_else(|p| p.into_inner()).values().filter(|list| !list.is_empty()).count()
    }

    pub fn connected_device_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .by_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(_, list)| !list.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        ids.sort();
        ids
    }
}

#[derive(Debug, Clone, Default)]
struct LiveStream {
    stream_id: String,
    reasoning_stream_id: String,
    text: String,
    reasoning: String,
}

/// An event of the bus with its number. The numbers follow each other, so a
/// phone notices that it missed one; and a chat that was just loaded says up to
/// which of them it was read, so nothing is shown twice.
#[derive(Debug, Clone)]
struct Numbered {
    seq: u64,
    event: Arc<BusEvent>,
}

/// What has come over the bus, counted by one task for all phones.
struct Feed {
    /// Number of the last event. It begins with the time, so the numbers go on
    /// growing when PUNI was started anew.
    seq: u64,
    /// What is being written in each chat, up to that event.
    streams: HashMap<String, LiveStream>,
    out: broadcast::Sender<Numbered>,
}

static FEED: LazyLock<Mutex<Feed>> = LazyLock::new(|| {
    let seq = chrono::Utc::now().timestamp_millis().max(0) as u64;
    Mutex::new(Feed { seq, streams: HashMap::new(), out: broadcast::channel(4096).0 })
});
/// The counting task, and whose bus it reads.
static TRACKER: Mutex<Option<(Weak<AppState>, JoinHandle<()>)>> = Mutex::new(None);

fn feed() -> std::sync::MutexGuard<'static, Feed> {
    FEED.lock().unwrap_or_else(|p| p.into_inner())
}

/// Starts the single background task that numbers the events for the phones and
/// tracks in-flight streamed assistant text and reasoning per chat, so
/// reconnecting phones receive `live_stream`.
pub fn ensure_live_stream_tracker(state: &Arc<AppState>) {
    let mut tracker = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((of, task)) = tracker.as_ref() {
        if !task.is_finished() && of.upgrade().is_some_and(|s| Arc::ptr_eq(&s, state)) {
            return;
        }
        task.abort();
    }
    feed().streams.clear();
    let mut rx = state.subscribe();
    let task = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let mut feed = feed();
                    feed.seq += 1;
                    if let Some(chat_id) = ev.chat_id.as_deref() {
                        follow(&mut feed.streams, chat_id, ev.parsed());
                    }
                    let numbered = Numbered { seq: feed.seq, event: Arc::new(ev) };
                    let _ = feed.out.send(numbered);
                }
                // The phones see the gap in the numbers.
                Err(RecvError::Lagged(missed)) => feed().seq += missed,
                Err(RecvError::Closed) => break,
            }
        }
    });
    *tracker = Some((Arc::downgrade(state), task));
}

fn follow(map: &mut HashMap<String, LiveStream>, chat_id: &str, event: AgentEvent) {
    match event {
        AgentEvent::Delta { stream_id, text } => {
            let entry = map.entry(chat_id.to_string()).or_default();
            if entry.stream_id != stream_id {
                entry.stream_id = stream_id;
                entry.text = text;
            } else {
                entry.text.push_str(&text);
            }
        }
        AgentEvent::ReasoningDelta { stream_id, text } => {
            let entry = map.entry(chat_id.to_string()).or_default();
            if entry.reasoning_stream_id != stream_id {
                entry.reasoning_stream_id = stream_id;
                entry.reasoning = text;
            } else {
                entry.reasoning.push_str(&text);
            }
        }
        AgentEvent::StreamReset { stream_ids } => {
            if stream_ids.is_empty() {
                map.remove(chat_id);
            } else if let Some(cur) = map.get_mut(chat_id) {
                if !cur.stream_id.is_empty() && stream_ids.iter().any(|s| s == &cur.stream_id) {
                    cur.stream_id.clear();
                    cur.text.clear();
                }
                if !cur.reasoning_stream_id.is_empty() && stream_ids.iter().any(|s| s == &cur.reasoning_stream_id) {
                    cur.reasoning_stream_id.clear();
                    cur.reasoning.clear();
                }
                if cur.text.is_empty() && cur.reasoning.is_empty() {
                    map.remove(chat_id);
                }
            }
        }
        // The history has the thought from here on. (No `stream_end` need follow: a
        // reply that only calls a tool has no words.)
        AgentEvent::ReasoningEnd { stream_id, .. } => {
            if let Some(cur) = map.get_mut(chat_id) {
                if cur.reasoning_stream_id.is_empty() || cur.reasoning_stream_id == stream_id {
                    cur.reasoning_stream_id.clear();
                    cur.reasoning.clear();
                }
                if cur.text.is_empty() && cur.reasoning.is_empty() {
                    map.remove(chat_id);
                }
            }
        }
        AgentEvent::StreamEnd { stream_id, .. } => {
            if let Some(cur) = map.get(chat_id) {
                if cur.stream_id.is_empty() || cur.stream_id == stream_id {
                    map.remove(chat_id);
                }
            }
        }
        AgentEvent::TurnEnd { .. } | AgentEvent::HistoryInvalidated => {
            map.remove(chat_id);
        }
        _ => {}
    }
}

/// What is being written in a chat right now, and the number of the event up to
/// which that is so.
pub fn live_stream_for(chat_id: &str) -> (u64, Option<Value>) {
    let feed = feed();
    let live = feed.streams.get(chat_id).map(|s| {
        let sid = if !s.stream_id.is_empty() { &s.stream_id } else { &s.reasoning_stream_id };
        json!({ "stream_id": sid, "text": s.text, "reasoning": s.reasoning })
    });
    (feed.seq, live)
}

fn enrich_bus_payload(chat_id: Option<&str>, mut payload: Value) -> Value {
    if payload.get("event").and_then(Value::as_str) == Some("approval_request") {
        if let (Some(cid), Some(id)) = (chat_id, payload.get("id").and_then(Value::as_str)) {
            if let Some(w) = crate::coding::approval::pending(cid).into_iter().find(|w| w.id == id) {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("remember".into(), json!(w.remember));
                    obj.insert("detail".into(), json!(w.detail));
                    if !obj.contains_key("why") {
                        obj.insert("why".into(), json!(w.why));
                    }
                }
            }
        }
    }
    payload
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_ws_upgrade(
    stream: TlsStream<TcpStream>,
    raw_prefix: Vec<u8>,
    state: Arc<AppState>,
    device_id: String,
    server_id: String,
    server_name: Arc<std::sync::RwLock<String>>,
    peer_ip: String,
    auth: Arc<AuthStore>,
    conns: Arc<Connections>,
    mut ending: watch::Receiver<Ending>,
) {
    let prefixed = PrefixedStream::new(raw_prefix, stream);
    let Ok(ws_stream) = tokio_tungstenite::accept_async(prefixed).await else {
        return;
    };
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let (conn_id, mut cmd_rx) = conns.register(&device_id);
    // Its access may have been taken away while the socket was being opened;
    // from here on it hears of that.
    if !auth.knows(&device_id) {
        conns.unregister(&device_id, conn_id);
        return say_goodbye(&mut ws_tx, Ending::Revoked).await;
    }
    let mut bus_rx = feed().out.subscribe();

    state.broadcast_all(&json!({ "event": "remote_changed" })).await;

    let name_now = server_name.read().map(|g| g.clone()).unwrap_or_default();
    let hello = json!({
        "type": "hello",
        "server_id": server_id,
        "name": name_now,
        "device_id": device_id,
    });
    if !send(&mut ws_tx, Message::Text(hello.to_string().into())).await {
        conns.unregister(&device_id, conn_id);
        state.broadcast_all(&json!({ "event": "remote_changed" })).await;
        return;
    }

    loop {
        // (Also when it ended while this socket was being opened.)
        let why = *ending.borrow_and_update();
        if why != Ending::No {
            say_goodbye(&mut ws_tx, why).await;
            break;
        }
        tokio::select! {
            changed = ending.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(WsMsg::Revoke) => {
                        say_goodbye(&mut ws_tx, Ending::Revoked).await;
                        break;
                    }
                    None => break,
                }
            }
            ev = bus_rx.recv() => {
                match ev {
                    Ok(Numbered { seq, event }) => {
                        let payload = enrich_bus_payload(event.chat_id.as_deref(), event.payload.clone());
                        let msg = json!({
                            "type": "bus",
                            "seq": seq,
                            "chat_id": event.chat_id,
                            "payload": payload,
                        });
                        if !send(&mut ws_tx, Message::Text(msg.to_string().into())).await {
                            break;
                        }
                    }
                    // The phone sees the gap in the numbers and reads its chat anew.
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(txt.as_str()) {
                            if v.get("type").and_then(Value::as_str) == Some("ping") {
                                auth.touch_device(&device_id, &peer_ip);
                                let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
                                let pong = json!({ "type": "pong", "ts": ts });
                                if !send(&mut ws_tx, Message::Text(pong.to_string().into())).await {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if !send(&mut ws_tx, Message::Pong(data)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
        }
    }

    conns.unregister(&device_id, conn_id);
    let _ = tokio::time::timeout(SEND_WAIT, ws_tx.close()).await;
    state.broadcast_all(&json!({ "event": "remote_changed" })).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(events: &[Value]) -> HashMap<String, LiveStream> {
        let mut streams = HashMap::new();
        for e in events {
            follow(&mut streams, "c", AgentEvent::from_value(e));
        }
        streams
    }

    /// A phone that opens a chat gets the thought with the history: it is not
    /// written any more, although the tool that was called may run for minutes.
    #[test]
    fn a_thought_that_has_ended_is_not_written_any_more() {
        let thinks = json!({ "event": "reasoning_delta", "stream_id": "r1", "text": "build " });
        let on = json!({ "event": "reasoning_delta", "stream_id": "r1", "text": "it" });
        let ends = json!({ "event": "reasoning_end", "stream_id": "r1", "text": "build it", "ms": 1200 });
        let tool = json!({ "event": "message", "kind": "tool_hint", "text": "exec", "tool_events": [{ "id": "c1", "name": "exec", "status": "running" }] });
        assert_eq!(told(&[thinks.clone(), on.clone()])["c"].reasoning, "build it");
        assert!(told(&[thinks.clone(), on.clone(), ends.clone(), tool]).is_empty());

        // The answer behind it goes on being written, and so does the next thought.
        let says = json!({ "event": "delta", "stream_id": "a1", "text": "Done" });
        let live = told(&[thinks.clone(), on, says, ends.clone()]);
        assert_eq!((live["c"].text.as_str(), live["c"].reasoning.as_str()), ("Done", ""));
        let next = json!({ "event": "reasoning_delta", "stream_id": "r2", "text": "and test" });
        assert_eq!(told(&[thinks, next, ends])["c"].reasoning, "and test");
    }
}
