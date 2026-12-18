//! A small MessagePack codec for JSON values: what socket.io's msgpack
//! parser (used by Mochat by default) puts on the wire. Binary and
//! extension values decode to strings / null; map keys become strings.

use serde_json::{Map, Number, Value};

pub fn encode(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    write(&mut out, v);
    out
}

fn write_len(out: &mut Vec<u8>, len: usize, fix: u8, fix_max: usize, codes: [u8; 3]) {
    if len <= fix_max {
        out.push(fix | len as u8);
    } else if len <= 0xff && codes[0] != 0 {
        out.extend([codes[0], len as u8]);
    } else if len <= 0xffff {
        out.push(codes[1]);
        out.extend((len as u16).to_be_bytes());
    } else {
        out.push(codes[2]);
        out.extend((len as u32).to_be_bytes());
    }
}

fn write(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(0xc0),
        Value::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                match u {
                    0..=0x7f => out.push(u as u8),
                    0x80..=0xff => out.extend([0xcc, u as u8]),
                    0x100..=0xffff => {
                        out.push(0xcd);
                        out.extend((u as u16).to_be_bytes());
                    }
                    0x1_0000..=0xffff_ffff => {
                        out.push(0xce);
                        out.extend((u as u32).to_be_bytes());
                    }
                    _ => {
                        out.push(0xcf);
                        out.extend(u.to_be_bytes());
                    }
                }
            } else if let Some(i) = n.as_i64() {
                if i >= -32 {
                    out.push(i as i8 as u8);
                } else if i >= i8::MIN as i64 {
                    out.extend([0xd0, i as i8 as u8]);
                } else if i >= i16::MIN as i64 {
                    out.push(0xd1);
                    out.extend((i as i16).to_be_bytes());
                } else if i >= i32::MIN as i64 {
                    out.push(0xd2);
                    out.extend((i as i32).to_be_bytes());
                } else {
                    out.push(0xd3);
                    out.extend(i.to_be_bytes());
                }
            } else {
                out.push(0xcb);
                out.extend(n.as_f64().unwrap_or(0.0).to_be_bytes());
            }
        }
        Value::String(s) => {
            write_len(out, s.len(), 0xa0, 31, [0xd9, 0xda, 0xdb]);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(a) => {
            write_len(out, a.len(), 0x90, 15, [0, 0xdc, 0xdd]);
            a.iter().for_each(|x| write(out, x));
        }
        Value::Object(o) => {
            write_len(out, o.len(), 0x80, 15, [0, 0xde, 0xdf]);
            for (k, x) in o {
                write(out, &Value::String(k.clone()));
                write(out, x);
            }
        }
    }
}

pub fn decode(data: &[u8]) -> Result<Value, String> {
    let mut r = Reader { data, pos: 0 };
    let v = r.value(0)?;
    Ok(v)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.data.len()).ok_or("msgpack: unexpected end of data")?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn uint(&mut self, n: usize) -> Result<u64, String> {
        Ok(self.take(n)?.iter().fold(0u64, |acc, b| (acc << 8) | *b as u64))
    }
    fn str(&mut self, n: usize) -> Result<Value, String> {
        Ok(Value::String(String::from_utf8_lossy(self.take(n)?).into_owned()))
    }
    fn array(&mut self, n: usize, depth: usize) -> Result<Value, String> {
        // Each element takes at least one byte: refuse impossible lengths.
        if n > self.data.len() - self.pos {
            return Err("msgpack: bad array length".into());
        }
        (0..n).map(|_| self.value(depth + 1)).collect::<Result<Vec<_>, _>>().map(Value::Array)
    }
    fn map(&mut self, n: usize, depth: usize) -> Result<Value, String> {
        if n > self.data.len() - self.pos {
            return Err("msgpack: bad map length".into());
        }
        let mut m = Map::new();
        for _ in 0..n {
            let k = match self.value(depth + 1)? {
                Value::String(s) => s,
                other => other.to_string(),
            };
            m.insert(k, self.value(depth + 1)?);
        }
        Ok(Value::Object(m))
    }
    fn ext(&mut self, n: usize) -> Result<Value, String> {
        self.take(1 + n)?;
        Ok(Value::Null)
    }
    fn value(&mut self, depth: usize) -> Result<Value, String> {
        if depth > 64 {
            return Err("msgpack: nested too deeply".into());
        }
        let b = self.take(1)?[0];
        let int = |i: i64| Value::Number(i.into());
        Ok(match b {
            0x00..=0x7f => int(b as i64),
            0x80..=0x8f => return self.map((b & 0x0f) as usize, depth),
            0x90..=0x9f => return self.array((b & 0x0f) as usize, depth),
            0xa0..=0xbf => return self.str((b & 0x1f) as usize),
            0xc0 => Value::Null,
            0xc2 => Value::Bool(false),
            0xc3 => Value::Bool(true),
            0xc4..=0xc6 => {
                let n = self.uint(1 << (b - 0xc4))? as usize;
                return self.str(n);
            }
            0xc7..=0xc9 => {
                let n = self.uint(1 << (b - 0xc7))? as usize;
                return self.ext(n);
            }
            0xca => Number::from_f64(f32::from_bits(self.uint(4)? as u32) as f64).map(Value::Number).unwrap_or(Value::Null),
            0xcb => Number::from_f64(f64::from_bits(self.uint(8)?)).map(Value::Number).unwrap_or(Value::Null),
            0xcc..=0xcf => Value::Number(self.uint(1 << (b - 0xcc))?.into()),
            0xd0 => int(self.uint(1)? as u8 as i8 as i64),
            0xd1 => int(self.uint(2)? as u16 as i16 as i64),
            0xd2 => int(self.uint(4)? as u32 as i32 as i64),
            0xd3 => int(self.uint(8)? as i64),
            0xd4..=0xd8 => return self.ext(1 << (b - 0xd4)),
            0xd9..=0xdb => {
                let n = self.uint(1 << (b - 0xd9))? as usize;
                return self.str(n);
            }
            0xdc | 0xdd => {
                let n = self.uint(if b == 0xdc { 2 } else { 4 })? as usize;
                return self.array(n, depth);
            }
            0xde | 0xdf => {
                let n = self.uint(if b == 0xde { 2 } else { 4 })? as usize;
                return self.map(n, depth);
            }
            0xe0..=0xff => int(b as i8 as i64),
            0xc1 => return Err("msgpack: reserved byte 0xc1".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn known_encodings() {
        assert_eq!(encode(&json!({ "type": 2 })), b"\x81\xa4type\x02");
        assert_eq!(encode(&json!(-1)), [0xff]);
        assert_eq!(encode(&json!(-33)), [0xd0, 0xdf]);
        assert_eq!(encode(&json!(300)), [0xcd, 0x01, 0x2c]);
        assert_eq!(encode(&json!(1.5)), [0xcb, 0x3f, 0xf8, 0, 0, 0, 0, 0, 0]);
        assert_eq!(encode(&json!([true, null])), [0x92, 0xc3, 0xc0]);
        let long = "x".repeat(40);
        assert_eq!(&encode(&json!(long))[..2], &[0xd9, 40]);
    }

    #[test]
    fn roundtrip() {
        let v = json!({
            "type": 2, "nsp": "/", "id": 70000,
            "data": ["claw.session.events", { "sessionId": "s1", "cursor": 4_294_967_296u64, "neg": -100000, "f": 0.25,
                     "events": [{ "content": "你好", "long": "y".repeat(300), "meta": {} }] }],
        });
        assert_eq!(decode(&encode(&v)).unwrap(), v);
        let big: Vec<Value> = (0..20).map(|i| json!(i)).collect();
        assert_eq!(decode(&encode(&json!(big))).unwrap(), json!(big));
    }

    #[test]
    fn hostile_input_is_an_error() {
        assert!(decode(&[0xdd, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(decode(&[0xdb, 0xff, 0xff, 0xff, 0xff, b'a']).is_err());
        assert!(decode(&[0x91; 100]).is_err());
        assert!(decode(&[]).is_err());
        assert_eq!(decode(&[0xc4, 2, b'h', b'i']).unwrap(), json!("hi"));
        assert_eq!(decode(&[0xd4, 1, 0]).unwrap(), Value::Null);
    }
}
