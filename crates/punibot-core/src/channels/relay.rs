//! Inbound handling and the relay.
//!
//! [`receive`] checks the sender, answers channel commands, transcribes
//! voice messages and starts the turn. The turn publishes its events on the
//! app bus with `chat_id` = the session key; one relay task per session
//! subscribes and turns them into channel messages:
//!
//! - `delta` → [`Channel::stream_update`] (throttled) on streaming channels,
//! - `stream_end` → the final text (streamed: last update; otherwise a
//!   message; text written before tool calls only with `sendProgress`),
//! - `message` tool hints → with `sendToolHints`; error answers always,
//! - `goal_status` running/idle → [`Channel::turn_started`]/`turn_finished`.
//!
//! The relay stays alive while turns run (including turns that start from
//! messages queued at the end of the previous one) and stops after a while
//! without activity.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::*;
use crate::agent::{admit, TurnInput, TurnRequest};
use crate::events::BusEvent;

const RELAY_IDLE: Duration = Duration::from_secs(180);

pub(crate) type Relays = Mutex<HashMap<String, RelayHandle>>;

pub(crate) struct RelayHandle {
    target: Arc<Mutex<Target>>,
    alive: Arc<AtomicBool>,
}

const AUDIO_EXTS: &[&str] = &["ogg", "oga", "opus", "mp3", "m4a", "wav", "webm", "aac", "flac", "amr", "mp4a"];

fn is_audio(p: &Path) -> bool {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).is_some_and(|e| AUDIO_EXTS.contains(&e.as_str()))
}

async fn transcribe(state: &AppState, cfg: &Config, path: &Path) -> Result<String, String> {
    if !cfg.tools.transcription.enabled {
        return Err("transcription is off".into());
    }
    let bytes = tokio::fs::read(path).await.map_err(|e| e.to_string())?;
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "audio.ogg".into());
    crate::media_ai::transcribe_audio_bytes(&state.http, cfg, &name, "", bytes).await
}

/// Drivers that call a chat direct, so that a stranger gets his code there,
/// although others read along: a Linear session stands under an issue.
const READ_BY_OTHERS: &[&str] = &["linear"];

/// Whether this is the private chat of somebody the owner has let in as a
/// person: approved by pairing, or with an entry of his own in `allowFrom`.
/// Whoever is let in by `*` or along with a whole group can be anybody, and
/// does not decide who else gets in.
fn known_in_private(ctx: &ChannelContext, msg: &Inbound) -> bool {
    let lists = [ctx.list("allowFrom"), ctx.list("dm.allowFrom")];
    let own = |id: &str| id != "*" && (lists.iter().flatten().any(|a| a == id) || crate::pairing::is_approved(&ctx.name, id));
    msg.is_dm && !READ_BY_OTHERS.contains(&ctx.name.as_str()) && (own(&msg.sender_id) || msg.authorization_id.as_deref().is_some_and(own))
}

pub(crate) async fn receive(ctx: &ChannelContext, channel: Arc<dyn Channel>, msg: Inbound) -> bool {
    let state = &ctx.state;
    let cfg = state.config.read().await.clone();
    let auth_id = msg.authorization_id.clone().unwrap_or_else(|| msg.sender_id.clone());
    let target = Target { chat_id: msg.chat_id.clone(), meta: msg.meta.clone() };
    let allowed = match msg.authorized {
        Some(v) => v,
        None => ctx.is_allowed(&auth_id),
    };
    if !allowed {
        if msg.is_dm && !msg.sender_id.is_empty() {
            let code = crate::pairing::generate_or_get_code(&ctx.name, &msg.sender_id);
            state.broadcast_all(&json!({ "event": "pairing_changed" })).await;
            let out = Outbound::text(target, pairing_reply(&code), OutKind::Pairing);
            if let Err(e) = send_with_retry(&cfg, channel.as_ref(), &out).await {
                eprintln!("{}: pairing reply failed: {e}", ctx.name);
            }
        }
        return false;
    }
    state.user_wrote();

    let session_key = msg.session_key.clone().unwrap_or_else(|| format!("{}:{}", ctx.name, msg.chat_id));
    let scope = state.resolve_session_scope(&session_key, &session_key).await;
    remember_target(state, &session_key, &ctx.name, &target, &scope, msg.is_dm);

    let mut text = msg.text.clone();
    let mut goal = false;
    let trimmed = text.trim().to_string();
    if trimmed.starts_with('/') {
        let known = known_in_private(ctx, &msg).then_some((ctx.name.as_str(), msg.sender_id.as_str()));
        match crate::commands::channel_command(state, &session_key, &trimmed, known).await {
            crate::commands::ChannelCommand::Reply(reply) => {
                if !reply.trim().is_empty() {
                    let out = Outbound::text(target, reply, OutKind::Command);
                    let _ = send_with_retry(&cfg, channel.as_ref(), &out).await;
                }
                return true;
            }
            crate::commands::ChannelCommand::Goal(task) => {
                goal = true;
                text = task;
            }
            crate::commands::ChannelCommand::NotACommand => {}
        }
    }

    // Other people write here: their words must not pass for PUNI's own notes.
    text = crate::tools::untrusted::defuse(&text).into_owned();
    let mut attachments: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for p in &msg.media {
        if is_audio(p) {
            match transcribe(state, &cfg, p).await {
                Ok(t) if !t.trim().is_empty() => notes.push(format!("[Voice message] {}", crate::tools::untrusted::defuse(t.trim()))),
                _ => attachments.push(p.to_string_lossy().to_string()),
            }
        } else {
            attachments.push(p.to_string_lossy().to_string());
        }
    }
    if !notes.is_empty() {
        let joined = notes.join("\n");
        text = if text.trim().is_empty() { joined } else { format!("{}\n\n{joined}", text.trim()) };
    }
    if text.trim().is_empty() && attachments.is_empty() {
        return false;
    }

    ensure_relay(state, &ctx.name, &session_key, target);
    let media_urls: Vec<Value> = attachments
        .iter()
        .map(|p| {
            let name = Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            json!({ "kind": crate::commands::attachment_kind(p), "name": name, "path": p })
        })
        .collect();
    let req = TurnRequest {
        chat_id: session_key.clone(),
        session_key,
        turn_id: uuid::Uuid::new_v4().simple().to_string(),
        input: Some(TurnInput::user(text, attachments, media_urls)),
        scope,
        temporary: false,
        model_preset: None,
        record_events: false,
        goal_start_requested: goal,
    };
    admit(state, req).await;
    true
}

/// Make sure a relay forwards the events of `session_key` to the channel,
/// replying to `target`.
pub(crate) fn ensure_relay(state: &Arc<AppState>, channel: &str, session_key: &str, target: Target) {
    let mut relays = state.channels.relays.lock().unwrap();
    if let Some(h) = relays.get(session_key) {
        if h.alive.load(Ordering::SeqCst) {
            *h.target.lock().unwrap() = target;
            return;
        }
    }
    // Subscribe now, before the turn starts, so no event is missed.
    let rx = state.events.subscribe();
    let handle = RelayHandle { target: Arc::new(Mutex::new(target)), alive: Arc::new(AtomicBool::new(true)) };
    let (t, a) = (handle.target.clone(), handle.alive.clone());
    relays.insert(session_key.to_string(), handle);
    tokio::spawn(relay_loop(state.clone(), channel.to_string(), session_key.to_string(), t, a, rx));
}

/// For turns not started by an incoming message (cron, triggers, subagent
/// reports) on a channel session: relay them to the stored target. Returns
/// false when the session is not a running channel's.
pub async fn ensure_relay_for_session(state: &Arc<AppState>, session_key: &str) -> bool {
    let Some((channel, rest)) = session_key.split_once(':') else { return false };
    if state.channels.get(channel).await.is_none() {
        return false;
    }
    let target = stored_target(state, session_key).unwrap_or_else(|| Target::new(rest));
    ensure_relay(state, channel, session_key, target);
    true
}

#[derive(Default)]
struct StreamBuf {
    text: String,
    dirty: bool,
    shown: bool,
    last: Option<Instant>,
}

async fn relay_loop(
    state: Arc<AppState>,
    name: String,
    session_key: String,
    target: Arc<Mutex<Target>>,
    alive: Arc<AtomicBool>,
    mut rx: broadcast::Receiver<BusEvent>,
) {
    let mut streams: HashMap<String, StreamBuf> = HashMap::new();
    let mut busy = false;
    let mut last_activity = Instant::now();
    loop {
        let interval = match state.channels.get(&name).await {
            Some((ch, _)) => ch.stream_interval(),
            None => Duration::from_secs(1),
        };
        let next_flush = streams
            .values()
            .filter(|b| b.dirty)
            .map(|b| b.last.map(|l| l + interval).unwrap_or_else(Instant::now))
            .min();
        let ev = tokio::select! {
            r = rx.recv() => match r {
                Ok(ev) => Some(ev),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = tokio::time::sleep_until(next_flush.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600)).into()), if next_flush.is_some() => None,
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                if !busy && last_activity.elapsed() > RELAY_IDLE {
                    break;
                }
                continue;
            }
        };
        let Some((ch, _)) = state.channels.get(&name).await else {
            if ev.is_none() {
                streams.values_mut().for_each(|b| b.dirty = false);
            }
            continue;
        };
        let tgt = target.lock().unwrap().clone();
        let Some(ev) = ev else {
            // Flush streams whose interval has passed.
            for (sid, b) in streams.iter_mut() {
                if b.dirty && b.last.is_none_or(|l| l.elapsed() >= interval) {
                    b.dirty = false;
                    b.last = Some(Instant::now());
                    if !b.text.trim().is_empty() && ch.stream_update(&tgt, sid, &b.text, false).await.is_ok() {
                        b.shown = true;
                    }
                }
            }
            continue;
        };
        if ev.chat_id.as_deref() != Some(session_key.as_str()) {
            continue;
        }
        last_activity = Instant::now();
        let p = &ev.payload;
        let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let cfg = state.config.read().await.clone();
        match p.get("event").and_then(Value::as_str).unwrap_or("") {
            "goal_status" => match s("status").as_str() {
                "running" => {
                    busy = true;
                    ch.turn_started(&tgt).await;
                }
                "idle" => {
                    busy = false;
                    streams.clear();
                    ch.turn_finished(&tgt).await;
                }
                _ => {}
            },
            "delta" if ch.streaming() => {
                let b = streams.entry(s("stream_id")).or_default();
                b.text.push_str(&s("text"));
                b.dirty = true;
            }
            "stream_reset" => {
                for sid in p.get("stream_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                    if let Some(b) = streams.remove(sid) {
                        if b.shown {
                            ch.stream_discard(&tgt, sid).await;
                        }
                    }
                }
            }
            "stream_end" => {
                let sid = s("stream_id");
                let text = s("text");
                let resuming = p.get("resuming").and_then(Value::as_bool).unwrap_or(false);
                let b = streams.remove(&sid);
                if text.trim().is_empty() {
                    continue;
                }
                let out = Outbound::text(tgt.clone(), text.clone(), if resuming { OutKind::Progress } else { OutKind::Answer });
                let sent = if ch.streaming() {
                    match ch.stream_update(&tgt, &sid, &text, true).await {
                        // Fall back to a plain message unless part of it is already shown.
                        Err(e) if !b.is_some_and(|b| b.shown) => {
                            eprintln!("{name}: streamed reply failed: {e}");
                            send_with_retry(&cfg, ch.as_ref(), &out).await
                        }
                        r => r,
                    }
                } else if !resuming || channel_flag(&cfg, &name, "sendProgress", true) {
                    send_with_retry(&cfg, ch.as_ref(), &out).await
                } else {
                    Ok(())
                };
                if let Err(e) = sent {
                    eprintln!("{name}: reply failed: {e}");
                    if !resuming {
                        undelivered(&state, &session_key, &text).await;
                    }
                }
            }
            "message" => {
                let kind = s("kind");
                let text = s("text");
                if text.trim().is_empty() {
                    continue;
                }
                let out = if kind == "tool_hint" {
                    if !channel_flag(&cfg, &name, "sendToolHints", true) {
                        continue;
                    }
                    Outbound::text(tgt, text, OutKind::ToolHint)
                } else if kind.is_empty() && s("turn_phase") == "answer" {
                    Outbound::text(tgt, text, OutKind::Answer)
                } else {
                    continue;
                };
                if let Err(e) = send_with_retry(&cfg, ch.as_ref(), &out).await {
                    eprintln!("{name}: message failed: {e}");
                    if out.kind == OutKind::Answer {
                        undelivered(&state, &session_key, &out.text).await;
                    }
                }
            }
            _ => {}
        }
    }
    alive.store(false, Ordering::SeqCst);
    let mut relays = state.channels.relays.lock().unwrap();
    if relays.get(&session_key).is_some_and(|h| Arc::ptr_eq(&h.alive, &alive)) {
        relays.remove(&session_key);
    }
}
