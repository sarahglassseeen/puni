//! WeChat CDN media crypto: AES-128-ECB with PKCS7 padding (as the iLink
//! reference plugin and nanobot do), the two AES key encodings seen in the
//! wild, MD5 for the upload checksum, SHA-256 for stable ids.

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Block};
use base64::Engine;

/// Encrypt with PKCS7 padding (always adds 1-16 bytes).
pub fn aes_ecb_encrypt(data: &[u8], key: &[u8; 16]) -> Vec<u8> {
    let cipher = Aes128::new(key.into());
    let pad = 16 - data.len() % 16;
    let mut out = Vec::with_capacity(data.len() + pad);
    out.extend_from_slice(data);
    out.resize(data.len() + pad, pad as u8);
    for chunk in out.chunks_mut(16) {
        cipher.encrypt_block(Block::from_mut_slice(chunk));
    }
    out
}

/// Decrypt and strip PKCS7 padding when it is valid (left as is otherwise,
/// like nanobot's `_pkcs7_unpad_safe`).
pub fn aes_ecb_decrypt(data: &[u8], key: &[u8; 16]) -> Result<Vec<u8>, String> {
    if !data.len().is_multiple_of(16) {
        return Err(format!("encrypted data is {} bytes, not a multiple of 16", data.len()));
    }
    let cipher = Aes128::new(key.into());
    let mut out = data.to_vec();
    for chunk in out.chunks_mut(16) {
        cipher.decrypt_block(Block::from_mut_slice(chunk));
    }
    if let Some(&pad) = out.last() {
        let n = pad as usize;
        if (1..=16).contains(&n) && out[out.len() - n..].iter().all(|&b| b == pad) {
            out.truncate(out.len() - n);
        }
    }
    Ok(out)
}

/// `media.aes_key`: base64 of the 16 raw key bytes (images) or base64 of
/// the key as 32 hex characters (files, voice, video).
pub fn parse_aes_key(b64: &str) -> Result<[u8; 16], String> {
    let s = b64.trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s.trim_end_matches('=')))
        .map_err(|e| format!("bad aes_key: {e}"))?;
    if let Ok(k) = <[u8; 16]>::try_from(decoded.as_slice()) {
        return Ok(k);
    }
    if decoded.len() == 32 {
        if let Some(k) = std::str::from_utf8(&decoded).ok().and_then(key_from_hex) {
            return Ok(k);
        }
    }
    Err(format!("aes_key must decode to 16 raw bytes or 32 hex characters, got {} bytes", decoded.len()))
}

/// A 16-byte key written as 32 hex characters (`image_item.aeskey`).
pub fn key_from_hex(s: &str) -> Option<[u8; 16]> {
    hex_decode(s)?.try_into().ok()
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    b
}

/// MD5 (RFC 1321) as lowercase hex: `getuploadurl` wants the file's MD5.
pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4_294_967_296.0) as u32).collect();
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    hex(&h.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_matches_fips197() {
        let key: [u8; 16] = std::array::from_fn(|i| i as u8);
        let plain = hex_decode("00112233445566778899aabbccddeeff").unwrap();
        let enc = aes_ecb_encrypt(&plain, &key);
        assert_eq!(enc.len(), 32, "a full block gets a whole padding block");
        assert_eq!(hex(&enc[..16]), "69c4e0d86a7b0430d8cdb78070b4c55a");
        assert_eq!(aes_ecb_decrypt(&enc, &key).unwrap(), plain);
    }

    #[test]
    fn pkcs7_roundtrip_and_sizes() {
        let key = [7u8; 16];
        for n in [0usize, 1, 15, 16, 17, 100] {
            let data: Vec<u8> = (0..n).map(|i| i as u8).collect();
            let enc = aes_ecb_encrypt(&data, &key);
            // nanobot's padded size: ceil((n + 1) / 16) * 16.
            assert_eq!(enc.len(), (n + 1).div_ceil(16) * 16);
            assert_eq!(aes_ecb_decrypt(&enc, &key).unwrap(), data);
        }
        assert!(aes_ecb_decrypt(&[1, 2, 3], &key).is_err());
    }

    #[test]
    fn both_key_encodings() {
        let raw: [u8; 16] = std::array::from_fn(|i| (i * 17) as u8);
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        assert_eq!(parse_aes_key(&b64(&raw)).unwrap(), raw);
        assert_eq!(parse_aes_key(&b64(hex(&raw).as_bytes())).unwrap(), raw);
        assert_eq!(key_from_hex(&hex(&raw)).unwrap(), raw);
        assert!(parse_aes_key(&b64(b"short")).is_err());
        assert!(key_from_hex("zz").is_none());
    }

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(&[b'a'; 1000]), "cabe45dcc9ae5b66ba86600cca6b8ba8");
        assert_eq!(md5_hex(b"The quick brown fox jumps over the lazy dog"), "9e107d9d372bb6826bd81d3542a419d6");
    }
}
