//! Socket.IO v5 over Engine.IO v4 (WebSocket transport only), written by
//! hand: the Engine.IO handshake (`0{...}`), ping/pong (`2`/`3`), and
//! Socket.IO packets in either encoding: text (`40`, `42[...]`, `43<id>[...]`)
//! or the msgpack parser (binary frames holding `{type, data, nsp, id}`).

use super::msgpack;
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    /// Namespace connect (client: auth payload; server: `{sid}`).
    Connect(Value),
    Disconnect,
    Event { id: Option<u64>, data: Vec<Value> },
    Ack { id: u64, data: Vec<Value> },
    ConnectError(Value),
}

impl Packet {
    fn type_id(&self) -> u8 {
        match self {
            Packet::Connect(_) => 0,
            Packet::Disconnect => 1,
            Packet::Event { .. } => 2,
            Packet::Ack { .. } => 3,
            Packet::ConnectError(_) => 4,
        }
    }

    fn parts(&self) -> (Option<u64>, Value) {
        match self {
            Packet::Connect(v) | Packet::ConnectError(v) => (None, v.clone()),
            Packet::Disconnect => (None, Value::Null),
            Packet::Event { id, data } => (*id, Value::Array(data.clone())),
            Packet::Ack { id, data } => (Some(*id), Value::Array(data.clone())),
        }
    }

    fn from_parts(t: u64, id: Option<u64>, data: Value) -> Option<Packet> {
        let list = |d: Value| match d {
            Value::Array(a) => a,
            Value::Null => Vec::new(),
            other => vec![other],
        };
        Some(match t {
            0 => Packet::Connect(data),
            1 => Packet::Disconnect,
            // 5/6: binary event/ack; Mochat sends none, keep the JSON part.
            2 | 5 => Packet::Event { id, data: list(data) },
            3 | 6 => Packet::Ack { id: id?, data: list(data) },
            4 => Packet::ConnectError(data),
            _ => return None,
        })
    }
}

/// Engine.IO message (`4`) carrying a text Socket.IO packet.
pub fn encode_text(p: &Packet) -> String {
    let (id, data) = p.parts();
    let mut s = format!("4{}", p.type_id());
    if let Some(id) = id {
        s.push_str(&id.to_string());
    }
    if !data.is_null() {
        s.push_str(&data.to_string());
    }
    s
}

/// A text Socket.IO packet (without the Engine.IO `4`).
pub fn decode_text(s: &str) -> Option<Packet> {
    let t = s.chars().next()?.to_digit(10)? as u64;
    let mut rest = &s[1..];
    if matches!(t, 5 | 6) {
        // Attachment count: `<n>-`.
        rest = rest.split_once('-').map(|(_, r)| r).unwrap_or(rest);
    }
    if rest.starts_with('/') {
        rest = rest.split_once(',').map(|(_, r)| r).unwrap_or("");
    }
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let id = rest[..digits].parse().ok();
    let body = rest[digits..].trim();
    let data = if body.is_empty() { Value::Null } else { serde_json::from_str(body).ok()? };
    Packet::from_parts(t, id, data)
}

/// A msgpack-parser packet (sent as a binary WebSocket frame).
pub fn encode_msgpack(p: &Packet) -> Vec<u8> {
    let (id, data) = p.parts();
    let mut m = json!({ "type": p.type_id(), "nsp": "/" });
    if !data.is_null() {
        m["data"] = data;
    }
    if let Some(id) = id {
        m["id"] = json!(id);
    }
    msgpack::encode(&m)
}

pub fn decode_msgpack(b: &[u8]) -> Option<Packet> {
    let v = msgpack::decode(b).ok()?;
    let t = v.get("type")?.as_u64()?;
    let id = v.get("id").and_then(Value::as_u64);
    Packet::from_parts(t, id, v.get("data").cloned().unwrap_or(Value::Null))
}

/// `ping` interval and timeout from the Engine.IO open packet `0{...}`.
pub fn parse_open(s: &str) -> Option<(u64, u64)> {
    let v: Value = serde_json::from_str(s.strip_prefix('0')?).ok()?;
    Some((v.get("pingInterval").and_then(Value::as_u64).unwrap_or(25000), v.get("pingTimeout").and_then(Value::as_u64).unwrap_or(20000)))
}

/// What an acknowledgement means to the caller: like python-socketio, one
/// argument is returned as is, several as a list.
pub fn ack_value(mut data: Vec<Value>) -> Value {
    match data.len() {
        0 => Value::Null,
        1 => data.remove(0),
        _ => Value::Array(data),
    }
}

/// `ws[s]://host/<path>/?EIO=4&transport=websocket` from an http(s) or
/// ws(s) base URL.
pub fn socket_url(base: &str, path: &str) -> Result<String, String> {
    let base = base.trim().trim_end_matches('/');
    let rest = if let Some(r) = base.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = base.strip_prefix("http://") {
        format!("ws://{r}")
    } else if base.starts_with("ws://") || base.starts_with("wss://") {
        base.to_string()
    } else {
        return Err(format!("bad socket URL: {base}"));
    };
    let path = path.trim().trim_matches('/');
    let path = if path.is_empty() { "socket.io" } else { path };
    Ok(format!("{rest}/{path}/?EIO=4&transport=websocket"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_packets() {
        assert_eq!(encode_text(&Packet::Connect(json!({ "token": "t" }))), r#"40{"token":"t"}"#);
        let ev = Packet::Event { id: Some(12), data: vec![json!("com.claw.im.subscribeSessions"), json!({ "limit": 1 })] };
        assert_eq!(encode_text(&ev), r#"4212["com.claw.im.subscribeSessions",{"limit":1}]"#);
        assert_eq!(encode_text(&Packet::Ack { id: 3, data: vec![] }), "433[]");
        assert_eq!(decode_text(r#"0{"sid":"abc"}"#), Some(Packet::Connect(json!({ "sid": "abc" }))));
        assert_eq!(decode_text(r#"2["claw.panel.events",{"a":1}]"#), Some(Packet::Event { id: None, data: vec![json!("claw.panel.events"), json!({ "a": 1 })] }));
        assert_eq!(decode_text(r#"37[{"result":true}]"#), Some(Packet::Ack { id: 7, data: vec![json!({ "result": true })] }));
        assert_eq!(decode_text(r#"4{"message":"unauthorized"}"#), Some(Packet::ConnectError(json!({ "message": "unauthorized" }))));
        assert_eq!(decode_text(r#"2/admin,5["x"]"#), Some(Packet::Event { id: Some(5), data: vec![json!("x")] }));
        assert_eq!(decode_text("1"), Some(Packet::Disconnect));
        assert_eq!(decode_text("2[broken"), None);
        assert_eq!(decode_text(""), None);
    }

    #[test]
    fn msgpack_packets() {
        let ev = Packet::Event { id: Some(1), data: vec![json!("e"), json!({ "k": [1, 2] })] };
        assert_eq!(decode_msgpack(&encode_msgpack(&ev)), Some(ev));
        let ack = Packet::Ack { id: 9, data: vec![json!({ "result": true })] };
        assert_eq!(decode_msgpack(&encode_msgpack(&ack)), Some(ack));
        let c = Packet::Connect(json!({ "token": "t" }));
        let raw = msgpack::decode(&encode_msgpack(&c)).unwrap();
        assert_eq!(raw, json!({ "type": 0, "nsp": "/", "data": { "token": "t" } }));
        assert_eq!(decode_msgpack(b"\x81\xa4type\x07"), None);
        assert_eq!(decode_msgpack(b"\xc1"), None);
    }

    #[test]
    fn handshake_and_urls() {
        assert_eq!(parse_open(r#"0{"sid":"x","pingInterval":1000,"pingTimeout":500}"#), Some((1000, 500)));
        assert_eq!(parse_open("40"), None);
        assert_eq!(socket_url("https://mochat.io/", "/socket.io").unwrap(), "wss://mochat.io/socket.io/?EIO=4&transport=websocket");
        assert_eq!(socket_url("http://127.0.0.1:9", "").unwrap(), "ws://127.0.0.1:9/socket.io/?EIO=4&transport=websocket");
        assert!(socket_url("mochat.io", "x").is_err());
        assert_eq!(ack_value(vec![json!(1)]), json!(1));
        assert_eq!(ack_value(vec![]), Value::Null);
    }
}
