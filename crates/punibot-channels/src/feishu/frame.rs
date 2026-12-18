//! The frames of the Feishu/Lark long connection (what the `lark_oapi` SDK
//! speaks): each WebSocket binary message is a protobuf `pbbs.Frame`:
//!
//! ```text
//! message Header { required string key = 1; required string value = 2; }
//! message Frame {
//!   required uint64 SeqID = 1;   required uint64 LogID = 2;
//!   required int32 service = 3;  required int32 method = 4;   // 0 control, 1 data
//!   repeated Header headers = 5;
//!   optional string payload_encoding = 6;  optional string payload_type = 7;
//!   optional bytes payload = 8;            optional string LogIDNew = 9;
//! }
//! ```
//!
//! Headers carry `type` (`ping`/`pong` on control frames, `event`/`card`
//! on data frames), `message_id`, `sum` and `seq` (a payload split over
//! several frames), `trace_id`. Data frames are acknowledged by sending the
//! same frame back with payload `{"code":200}` and a `biz_rt` header.
//! Encoded and decoded by hand: a varint / length-delimited codec.

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const METHOD_CONTROL: i32 = 0;
pub const METHOD_DATA: i32 = 1;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Frame {
    pub seq_id: u64,
    pub log_id: u64,
    pub service: i32,
    pub method: i32,
    pub headers: Vec<(String, String)>,
    pub payload_encoding: Option<String>,
    pub payload_type: Option<String>,
    pub payload: Option<Vec<u8>>,
    pub log_id_new: Option<String>,
}

impl Frame {
    /// The first header with this key.
    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The keep-alive ping the client sends (control frame, `type: ping`).
    pub fn ping(service: i32) -> Self {
        Frame { service, method: METHOD_CONTROL, headers: vec![("type".into(), "ping".into())], ..Default::default() }
    }

    /// A data frame (used by tests and fake servers).
    pub fn data(service: i32, headers: &[(&str, &str)], payload: Vec<u8>) -> Self {
        Frame {
            service,
            method: METHOD_DATA,
            headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            payload: Some(payload),
            ..Default::default()
        }
    }

    /// The acknowledgement of a data frame: the same frame with a `biz_rt`
    /// header (handling time in ms) and payload `{"code":200}`.
    pub fn ack(mut self, biz_rt_ms: u128) -> Self {
        self.headers.push(("biz_rt".into(), biz_rt_ms.to_string()));
        self.payload = Some(br#"{"code":200}"#.to_vec());
        self
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.payload.as_ref().map_or(0, Vec::len));
        put_varint_field(&mut out, 1, self.seq_id);
        put_varint_field(&mut out, 2, self.log_id);
        // int32 is sign-extended to 64 bits on the wire.
        put_varint_field(&mut out, 3, self.service as i64 as u64);
        put_varint_field(&mut out, 4, self.method as i64 as u64);
        for (k, v) in &self.headers {
            let mut h = Vec::with_capacity(k.len() + v.len() + 4);
            put_bytes_field(&mut h, 1, k.as_bytes());
            put_bytes_field(&mut h, 2, v.as_bytes());
            put_bytes_field(&mut out, 5, &h);
        }
        if let Some(s) = &self.payload_encoding {
            put_bytes_field(&mut out, 6, s.as_bytes());
        }
        if let Some(s) = &self.payload_type {
            put_bytes_field(&mut out, 7, s.as_bytes());
        }
        if let Some(p) = &self.payload {
            put_bytes_field(&mut out, 8, p);
        }
        if let Some(s) = &self.log_id_new {
            put_bytes_field(&mut out, 9, s.as_bytes());
        }
        out
    }

    /// Parse a frame; unknown fields are skipped, malformed input is an error.
    pub fn decode(buf: &[u8]) -> Result<Self, String> {
        let mut f = Frame::default();
        let mut r = Reader { buf, pos: 0 };
        while !r.done() {
            let (field, wire) = r.key()?;
            match (field, wire) {
                (1, 0) => f.seq_id = r.varint()?,
                (2, 0) => f.log_id = r.varint()?,
                (3, 0) => f.service = r.varint()? as i64 as i32,
                (4, 0) => f.method = r.varint()? as i64 as i32,
                (5, 2) => f.headers.push(decode_header(r.bytes()?)?),
                (6, 2) => f.payload_encoding = Some(lossy(r.bytes()?)),
                (7, 2) => f.payload_type = Some(lossy(r.bytes()?)),
                (8, 2) => f.payload = Some(r.bytes()?.to_vec()),
                (9, 2) => f.log_id_new = Some(lossy(r.bytes()?)),
                _ => r.skip(wire)?,
            }
        }
        Ok(f)
    }
}

fn decode_header(buf: &[u8]) -> Result<(String, String), String> {
    let (mut key, mut value) = (String::new(), String::new());
    let mut r = Reader { buf, pos: 0 };
    while !r.done() {
        match r.key()? {
            (1, 2) => key = lossy(r.bytes()?),
            (2, 2) => value = lossy(r.bytes()?),
            (_, wire) => r.skip(wire)?,
        }
    }
    Ok((key, value))
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_varint_field(out: &mut Vec<u8>, field: u32, v: u64) {
    put_varint(out, (field as u64) << 3);
    put_varint(out, v);
}

fn put_bytes_field(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    put_varint(out, ((field as u64) << 3) | 2);
    put_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn varint(&mut self) -> Result<u64, String> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *self.buf.get(self.pos).ok_or("truncated varint")?;
            self.pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("varint too long".into())
    }

    /// A field key: (field number, wire type).
    fn key(&mut self) -> Result<(u64, u8), String> {
        let k = self.varint()?;
        Ok((k >> 3, (k & 7) as u8))
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let len = usize::try_from(self.varint()?).map_err(|_| "length too large")?;
        let end = self.pos.checked_add(len).filter(|&e| e <= self.buf.len()).ok_or("truncated field")?;
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn skip(&mut self, wire: u8) -> Result<(), String> {
        let n = match wire {
            0 => return self.varint().map(|_| ()),
            1 => 8,
            2 => return self.bytes().map(|_| ()),
            5 => 4,
            w => return Err(format!("unsupported wire type {w}")),
        };
        if self.pos + n > self.buf.len() {
            return Err("truncated field".into());
        }
        self.pos += n;
        Ok(())
    }
}

/// Reassembles payloads split over several data frames (`sum` > 1).
#[derive(Default)]
pub struct Parts {
    /// Per message id: when the first part came, and the parts so far.
    pending: HashMap<String, (Instant, PartList)>,
}

type PartList = Vec<Option<Vec<u8>>>;

/// Parts older than this are dropped.
const PARTS_TTL: Duration = Duration::from_secs(30);
const MAX_PARTS: usize = 1024;

impl Parts {
    /// Add part `seq` (0-based) of `sum`; returns the whole payload once
    /// every part arrived.
    pub fn add(&mut self, message_id: &str, sum: usize, seq: usize, data: Vec<u8>) -> Option<Vec<u8>> {
        self.pending.retain(|_, (t, _)| t.elapsed() < PARTS_TTL);
        if sum <= 1 {
            return Some(data);
        }
        if sum > MAX_PARTS || seq >= sum {
            return None;
        }
        let entry = self.pending.entry(message_id.to_string()).or_insert_with(|| (Instant::now(), vec![None; sum]));
        if entry.1.len() != sum {
            *entry = (Instant::now(), vec![None; sum]);
        }
        entry.1[seq] = Some(data);
        if entry.1.iter().any(Option::is_none) {
            return None;
        }
        let (_, parts) = self.pending.remove(message_id)?;
        Some(parts.into_iter().flatten().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_matches_protobuf_bytes() {
        // SeqID=0, LogID=0, service=7, method=0, headers=[type=ping]
        let expected = [0x08, 0x00, 0x10, 0x00, 0x18, 0x07, 0x20, 0x00, 0x2a, 0x0c, 0x0a, 0x04, b't', b'y', b'p', b'e', 0x12, 0x04, b'p', b'i', b'n', b'g'];
        assert_eq!(Frame::ping(7).encode(), expected);
        assert_eq!(Frame::decode(&expected).unwrap(), Frame::ping(7));
    }

    #[test]
    fn round_trip_with_all_fields() {
        let f = Frame {
            seq_id: 300,
            log_id: u64::MAX,
            service: -5,
            method: METHOD_DATA,
            headers: vec![("type".into(), "event".into()), ("message_id".into(), "m-1".into()), ("sum".into(), "1".into())],
            payload_encoding: Some("json".into()),
            payload_type: Some("x".into()),
            payload: Some("{\"a\":\"é\"}".as_bytes().to_vec()),
            log_id_new: Some("L".into()),
        };
        let bytes = f.encode();
        // 300 = 0xAC 0x02 as a varint.
        assert_eq!(&bytes[..3], &[0x08, 0xac, 0x02]);
        let back = Frame::decode(&bytes).unwrap();
        assert_eq!(back, f);
        assert_eq!(back.header("message_id"), Some("m-1"));
        assert_eq!(back.header("missing"), None);
    }

    #[test]
    fn unknown_fields_are_skipped() {
        let mut bytes = Frame::ping(1).encode();
        // field 15 varint, field 16 fixed64, field 17 bytes, field 18 fixed32
        bytes.extend_from_slice(&[0x78, 0x05]);
        bytes.extend_from_slice(&[0x81, 0x01, 1, 2, 3, 4, 5, 6, 7, 8]);
        bytes.extend_from_slice(&[0x8a, 0x01, 0x02, b'h', b'i']);
        bytes.extend_from_slice(&[0x95, 0x01, 1, 2, 3, 4]);
        assert_eq!(Frame::decode(&bytes).unwrap(), Frame::ping(1));
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        let good = Frame::data(1, &[("type", "event")], b"{}".to_vec()).encode();
        for cut in 1..good.len() {
            let _ = Frame::decode(&good[..cut]);
        }
        assert!(Frame::decode(&[0x42, 0xff]).is_err()); // length beyond the end
        assert!(Frame::decode(&[0xff; 11]).is_err()); // endless varint
        assert!(Frame::decode(&[0x0b]).is_err()); // wire type 3 (groups)
        assert_eq!(Frame::decode(&[]).unwrap(), Frame::default());
    }

    #[test]
    fn ack_keeps_the_frame_and_sets_the_payload() {
        let f = Frame::data(9, &[("type", "event"), ("message_id", "m")], b"{\"big\":1}".to_vec());
        let a = Frame::decode(&f.clone().ack(3).encode()).unwrap();
        assert_eq!(a.service, 9);
        assert_eq!(a.method, METHOD_DATA);
        assert_eq!(a.header("message_id"), Some("m"));
        assert_eq!(a.header("biz_rt"), Some("3"));
        assert_eq!(a.payload.as_deref(), Some(&br#"{"code":200}"#[..]));
    }

    #[test]
    fn parts_are_reassembled_in_order() {
        let mut p = Parts::default();
        assert_eq!(p.add("m", 1, 0, b"whole".to_vec()), Some(b"whole".to_vec()));
        assert_eq!(p.add("m", 3, 2, b"c".to_vec()), None);
        assert_eq!(p.add("m", 3, 0, b"a".to_vec()), None);
        assert_eq!(p.add("other", 2, 0, b"x".to_vec()), None);
        assert_eq!(p.add("m", 3, 1, b"b".to_vec()), Some(b"abc".to_vec()));
        assert_eq!(p.add("m", 3, 5, b"bad".to_vec()), None);
        assert_eq!(p.add("other", 2, 1, b"y".to_vec()), Some(b"xy".to_vec()));
        assert!(p.pending.is_empty());
    }
}
