//! The Discord gateway connection: HELLO → IDENTIFY (or RESUME) → events.
//! Heartbeats start after `interval * jitter` and carry the last sequence
//! number; a heartbeat that was never ACKed marks a zombie connection,
//! which is dropped and resumed. Drops, op 7 (reconnect) and resumable
//! op 9 (invalid session) resume the session at `resume_gateway_url`.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::Stop;
use serde_json::{json, Value};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use super::ws::{self, Ws};
use super::Discord;
use crate::util;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// Close code we send when we want to resume later (1000/1001 end the session).
const CLOSE_RESUMABLE: u16 = 4000;

/// What survives a reconnect: the session to resume and the last sequence number.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Session {
    pub id: Option<String>,
    pub resume_url: Option<String>,
    pub seq: Option<u64>,
}

impl Session {
    /// Where to connect: the resume URL while the session can be resumed.
    pub fn url(&self, gateway: &str) -> String {
        match (&self.id, &self.resume_url) {
            (Some(_), Some(u)) if !u.is_empty() => {
                if u.contains('?') {
                    u.clone()
                } else {
                    format!("{}/?v=10&encoding=json", u.trim_end_matches('/'))
                }
            }
            _ => gateway.to_string(),
        }
    }

    /// Remember the sequence number `s` of a received payload.
    pub fn track(&mut self, payload: &Value) {
        if let Some(s) = payload.get("s").and_then(Value::as_u64) {
            self.seq = Some(s);
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The first payload after HELLO: RESUME when possible, else IDENTIFY.
    pub fn login(&self, token: &str, intents: i64) -> Value {
        match &self.id {
            Some(id) => json!({ "op": 6, "d": { "token": token, "session_id": id, "seq": self.seq } }),
            None => json!({
                "op": 2,
                "d": {
                    "token": token,
                    "intents": intents,
                    "properties": { "os": "windows", "browser": "punibot", "device": "punibot" },
                },
            }),
        }
    }
}

/// Heartbeat timing and ACK tracking for one connection.
#[derive(Debug)]
pub(crate) struct Heartbeat {
    interval: Duration,
    pub next: Instant,
    acked: bool,
}

impl Heartbeat {
    /// The first beat is due after `interval * jitter` (jitter in 0..1).
    pub fn new(interval: Duration, jitter: f64, now: Instant) -> Self {
        Self { interval, next: now + interval.mul_f64(jitter.clamp(0.0, 1.0)), acked: true }
    }

    /// Called when `next` is reached. `Ok`: send a heartbeat now. `Err`: the
    /// previous heartbeat was never ACKed, the connection is a zombie.
    pub fn beat(&mut self, now: Instant) -> Result<(), ()> {
        if !self.acked {
            return Err(());
        }
        self.acked = false;
        self.next = now + self.interval;
        Ok(())
    }

    pub fn ack(&mut self) {
        self.acked = true;
    }
}

/// What a gateway close code means for us.
#[derive(Debug, PartialEq)]
pub(crate) enum CloseAction {
    /// Reconnecting cannot help (bad token, intents): stop with this error.
    Fatal(String),
    /// The session is gone: identify again.
    Identify,
    /// Reconnect and resume.
    Resume,
}

pub(crate) fn close_action(code: u16) -> CloseAction {
    match code {
        4004 => CloseAction::Fatal(
            "Discord rejected the bot token (gateway close code 4004). Copy the token again from the Discord Developer Portal (Bot → Reset Token).".into(),
        ),
        4010..=4012 => CloseAction::Fatal(format!("Discord closed the gateway with code {code} (shard or API version not accepted).")),
        4013 => CloseAction::Fatal("Discord rejected the gateway intents (close code 4013): `intents` is not a valid value.".into()),
        4014 => CloseAction::Fatal(
            "Discord refused a privileged intent (close code 4014). In the Discord Developer Portal open your app → Bot → Privileged Gateway Intents and turn on \"Message Content Intent\" (punibot needs it to read messages), or remove that intent from `intents`.".into(),
        ),
        4007 | 4009 => CloseAction::Identify,
        _ => CloseAction::Resume,
    }
}

/// How one connection ended.
enum End {
    Stopped,
    Fatal(String),
    /// Reconnect after `delay` (or the usual backoff).
    Retry { error: String, delay: Option<Duration> },
}

fn retry(error: impl Into<String>) -> End {
    End::Retry { error: error.into(), delay: None }
}

/// A number in 0..1 for jitter.
pub(crate) fn rand_unit() -> f64 {
    (uuid::Uuid::new_v4().as_u128() as u64 >> 11) as f64 / (1u64 << 53) as f64
}

/// Keep a gateway connection up until `stop` fires or a fatal error.
pub(crate) async fn run(bot: Arc<Discord>, mut stop: Stop) -> Result<(), String> {
    let mut session = Session::default();
    let mut failures = 0u32;
    loop {
        let mut ready = false;
        let end = connection(&bot, &mut session, &mut stop, &mut ready).await;
        if ready {
            failures = 0;
        }
        match end {
            End::Stopped => return Ok(()),
            End::Fatal(e) => return Err(e),
            End::Retry { error, delay } => {
                eprintln!("discord: {error}; reconnecting");
                bot.ctx.set_reconnecting(&error);
                let wait = delay.unwrap_or_else(|| util::backoff(failures));
                failures += 1;
                if !stop.sleep(wait).await {
                    return Ok(());
                }
            }
        }
    }
}

/// Why reading the next payload failed.
struct Closed {
    code: Option<u16>,
    error: String,
}

/// The next JSON payload (text frame) from the gateway.
async fn next_payload(socket: &mut Ws) -> Result<Value, Closed> {
    loop {
        match socket.next().await {
            None => return Err(Closed { code: None, error: "the gateway closed the connection".into() }),
            Some(Err(e)) => return Err(Closed { code: None, error: format!("gateway connection failed: {e}") }),
            Some(Ok(Message::Text(t))) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    return Ok(v);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                let code = frame.as_ref().map(|f| u16::from(f.code));
                let reason = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                return Err(Closed { code, error: format!("the gateway closed the connection ({} {reason})", code.unwrap_or(0)) });
            }
            Some(Ok(_)) => {}
        }
    }
}

async fn send(socket: &mut Ws, payload: Value) -> Result<(), String> {
    socket.send(Message::Text(payload.to_string().into())).await.map_err(|e| format!("gateway send failed: {e}"))
}

async fn close(socket: &mut Ws, code: u16) {
    let frame = CloseFrame { code: CloseCode::from(code), reason: "".into() };
    let _ = tokio::time::timeout(Duration::from_secs(2), socket.close(Some(frame))).await;
}

/// Turn a close into the next step, resetting the session when it is gone.
fn on_closed(closed: Closed, session: &mut Session) -> End {
    match closed.code.map(close_action) {
        Some(CloseAction::Fatal(e)) => End::Fatal(e),
        Some(CloseAction::Identify) => {
            session.reset();
            retry(closed.error)
        }
        _ => retry(closed.error),
    }
}

/// One gateway connection, from connect to close.
async fn connection(bot: &Arc<Discord>, session: &mut Session, stop: &mut Stop, ready: &mut bool) -> End {
    let url = session.url(&bot.cfg.gateway_url);
    let proxy = bot.ws_proxy().await;
    let mut socket = tokio::select! {
        r = ws::connect(&url, proxy.as_deref(), CONNECT_TIMEOUT) => match r {
            Ok(s) => s,
            Err(e) => return retry(format!("cannot connect to the Discord gateway: {e}")),
        },
        _ = stop.wait() => return End::Stopped,
    };

    let hello = tokio::select! {
        r = tokio::time::timeout(HELLO_TIMEOUT, next_payload(&mut socket)) => r,
        _ = stop.wait() => return End::Stopped,
    };
    let hello = match hello {
        Ok(Ok(p)) => p,
        Ok(Err(closed)) => return on_closed(closed, session),
        Err(_) => return retry("no HELLO from the Discord gateway"),
    };
    if hello.get("op").and_then(Value::as_u64) != Some(10) {
        return retry("the Discord gateway did not start with HELLO");
    }
    let interval_ms = hello.pointer("/d/heartbeat_interval").and_then(Value::as_u64).unwrap_or(41_250).clamp(100, 600_000);
    let mut heartbeat = Heartbeat::new(Duration::from_millis(interval_ms), rand_unit(), Instant::now());

    if let Err(e) = send(&mut socket, session.login(&bot.cfg.token, bot.cfg.intents)).await {
        return retry(e);
    }

    loop {
        tokio::select! {
            _ = stop.wait() => {
                close(&mut socket, 1000).await;
                return End::Stopped;
            }
            _ = tokio::time::sleep_until(heartbeat.next) => {
                if heartbeat.beat(Instant::now()).is_err() {
                    close(&mut socket, CLOSE_RESUMABLE).await;
                    return retry("no heartbeat ACK from Discord (zombie connection)");
                }
                if let Err(e) = send(&mut socket, json!({ "op": 1, "d": session.seq })).await {
                    return retry(e);
                }
            }
            frame = next_payload(&mut socket) => {
                let payload = match frame {
                    Ok(p) => p,
                    Err(closed) => return on_closed(closed, session),
                };
                session.track(&payload);
                let data = payload.get("d").cloned().unwrap_or(Value::Null);
                match payload.get("op").and_then(Value::as_u64) {
                    Some(0) => match payload.get("t").and_then(Value::as_str).unwrap_or("") {
                        "READY" => {
                            session.id = data.get("session_id").and_then(Value::as_str).map(str::to_string);
                            session.resume_url = data.get("resume_gateway_url").and_then(Value::as_str).map(str::to_string);
                            let name = bot.set_me(data.get("user").unwrap_or(&Value::Null));
                            bot.ctx.set_connected(Some(format!("bot @{name}")));
                            *ready = true;
                        }
                        "RESUMED" => {
                            bot.ctx.set_connected(None);
                            *ready = true;
                        }
                        t => bot.dispatch(t, data),
                    },
                    // The gateway asks for a heartbeat right now.
                    Some(1) => {
                        if let Err(e) = send(&mut socket, json!({ "op": 1, "d": session.seq })).await {
                            return retry(e);
                        }
                    }
                    Some(7) => {
                        close(&mut socket, CLOSE_RESUMABLE).await;
                        return End::Retry { error: "Discord asked to reconnect".into(), delay: Some(Duration::ZERO) };
                    }
                    Some(9) => {
                        // `d` says whether the session can still be resumed.
                        if data.as_bool() != Some(true) {
                            session.reset();
                        }
                        close(&mut socket, CLOSE_RESUMABLE).await;
                        let wait = Duration::from_millis(1000 + (rand_unit() * 4000.0) as u64);
                        return End::Retry { error: "Discord invalidated the session".into(), delay: Some(wait) };
                    }
                    Some(11) => heartbeat.ack(),
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_resumes_at_the_resume_url_with_the_last_sequence() {
        let mut s = Session::default();
        assert_eq!(s.url("wss://gw/?v=10"), "wss://gw/?v=10");
        assert_eq!(s.login("tok", 1)["op"], 2);
        s.id = Some("abc".into());
        s.resume_url = Some("wss://resume.discord.gg".into());
        s.track(&json!({ "op": 0, "s": 42 }));
        s.track(&json!({ "op": 11, "s": null }));
        assert_eq!(s.seq, Some(42));
        assert_eq!(s.url("wss://gw/?v=10"), "wss://resume.discord.gg/?v=10&encoding=json");
        let login = s.login("tok", 1);
        assert_eq!(login, json!({ "op": 6, "d": { "token": "tok", "session_id": "abc", "seq": 42 } }));
        s.reset();
        assert_eq!(s, Session::default());
    }

    #[test]
    fn heartbeat_starts_after_jitter_and_detects_zombies() {
        let now = Instant::now();
        let mut hb = Heartbeat::new(Duration::from_millis(1000), 0.25, now);
        assert_eq!(hb.next, now + Duration::from_millis(250));
        assert!(hb.beat(now).is_ok());
        assert_eq!(hb.next, now + Duration::from_millis(1000));
        hb.ack();
        assert!(hb.beat(now).is_ok());
        // No ACK for that one: zombie.
        assert!(hb.beat(now).is_err());
    }

    #[test]
    fn close_codes() {
        assert!(matches!(close_action(4004), CloseAction::Fatal(e) if e.contains("token")));
        assert!(matches!(close_action(4014), CloseAction::Fatal(e) if e.contains("Message Content Intent")));
        assert!(matches!(close_action(4013), CloseAction::Fatal(_)));
        // Words for the owner: the arrows in them had been encoded twice.
        for code in [4004, 4014] {
            assert!(matches!(close_action(code), CloseAction::Fatal(e) if e.contains("Bot → ") && !e.contains('â')), "{code}");
        }
        assert_eq!(close_action(4009), CloseAction::Identify);
        assert_eq!(close_action(4000), CloseAction::Resume);
        assert_eq!(close_action(1006), CloseAction::Resume);
    }

    #[test]
    fn jitter_is_in_range() {
        for _ in 0..100 {
            let r = rand_unit();
            assert!((0.0..1.0).contains(&r));
        }
    }
}
