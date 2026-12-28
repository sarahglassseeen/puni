//! ECDSA P-256 self-signed TLS identity generation, persistence, and `rustls` server config.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use chrono::{Datelike, Duration, Utc};
use rcgen::{date_time_ymd, CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use ring::digest::{digest, SHA256};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer};
use serde::{Deserialize, Serialize};
use tokio_rustls::rustls;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerIdentity {
    pub server_id: String,
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
}

pub fn remote_dir() -> PathBuf {
    crate::config::data_dir().join("remote")
}

pub fn server_json_path() -> PathBuf {
    remote_dir().join("server.json")
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let d = digest(&SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&sha256_bytes(data))
}

pub fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let s = hex.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Atomically writes `bytes` to `path` via a sibling temporary file + rename.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("data");
    let tmp_path = parent.join(format!("{file_name}.tmp.{}.{}", std::process::id(), uuid::Uuid::new_v4().simple()));
    let write_res = (|| {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok::<(), std::io::Error>(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = crate::config::move_over(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

fn decode_pem_blocks(pem: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let mut label: Option<String> = None;
    let mut b64 = String::new();
    for raw_line in pem.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ").and_then(|s| s.strip_suffix("-----")) {
            label = Some(rest.trim().to_string());
            b64.clear();
        } else if let Some(rest) = line.strip_prefix("-----END ").and_then(|s| s.strip_suffix("-----")) {
            if let Some(expected) = label.take() {
                if expected != rest.trim() {
                    return Err(format!("mismatched PEM block labels: {expected} vs {}", rest.trim()));
                }
                let der = base64::engine::general_purpose::STANDARD
                    .decode(&b64)
                    .map_err(|e| format!("invalid PEM base64: {e}"))?;
                out.push((expected, der));
            }
            b64.clear();
        } else if label.is_some() && !line.is_empty() {
            b64.push_str(line);
        }
    }
    if label.is_some() {
        return Err("unterminated PEM block".into());
    }
    Ok(out)
}

fn parse_certs(cert_pem: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let blocks = decode_pem_blocks(cert_pem)?;
    let certs: Vec<CertificateDer<'static>> = blocks
        .into_iter()
        .filter(|(label, _)| label == "CERTIFICATE")
        .map(|(_, der)| CertificateDer::from(der))
        .collect();
    if certs.is_empty() {
        return Err("no CERTIFICATE block found in server cert PEM".into());
    }
    Ok(certs)
}

fn parse_private_key(key_pem: &str) -> Result<PrivateKeyDer<'static>, String> {
    let blocks = decode_pem_blocks(key_pem)?;
    for (label, der) in blocks {
        match label.as_str() {
            "PRIVATE KEY" => return Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der))),
            "EC PRIVATE KEY" => return Ok(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der))),
            _ => {}
        }
    }
    Err("no supported PRIVATE KEY block found in server key PEM".into())
}

/// Generates a fresh ECDSA P-256 self-signed X.509 v3 certificate valid from
/// yesterday through 10 years from today.
pub fn generate_identity(existing_server_id: Option<String>) -> Result<ServerIdentity, String> {
    let server_id = existing_server_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| format!("failed to generate ECDSA P-256 keypair: {e}"))?;

    let sans = vec!["puni.local".to_string(), "localhost".to_string(), "127.0.0.1".to_string()];
    let mut params = CertificateParams::new(sans)
        .map_err(|e| format!("failed to build certificate parameters: {e}"))?;
    params.distinguished_name.push(DnType::CommonName, "PUNI Remote");

    let now = Utc::now();
    // Use yesterday's UTC midnight (between 24h and 48h in the past) to avoid
    // clock-skew rejections on newly paired phones.
    let nb = now - Duration::hours(24);
    let na = now + Duration::days(3650);
    params.not_before = date_time_ymd(nb.year(), nb.month() as u8, nb.day() as u8);
    params.not_after = date_time_ymd(na.year(), na.month() as u8, na.day() as u8);

    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| format!("failed to self-sign certificate: {e}"))?;

    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    let fingerprint = sha256_hex(cert.der());

    Ok(ServerIdentity { server_id, cert_pem, key_pem, fingerprint })
}

pub fn save_identity(id: &ServerIdentity) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(id).map_err(|e| format!("serialize server.json: {e}"))?;
    atomic_write(&server_json_path(), &bytes).map_err(|e| format!("write server.json: {e}"))
}

/// What the file says; `None` when there is none, or none that is text. One that
/// another program holds for a moment is waited for.
fn read_when_free(path: &Path) -> Result<Option<String>, String> {
    use std::io::ErrorKind::{InvalidData, NotFound};
    let mut tries = 0;
    loop {
        match fs::read_to_string(path) {
            Ok(raw) => return Ok(Some(raw)),
            Err(e) if matches!(e.kind(), NotFound | InvalidData) => return Ok(None),
            Err(_) if tries < 8 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        }
    }
}

/// Loads `server.json` if valid, otherwise creates and persists a new identity.
/// (Not when it cannot be read right now: no phone would know a new one.)
pub fn load_or_create() -> Result<ServerIdentity, String> {
    if let Some(raw) = read_when_free(&server_json_path())? {
        if let Ok(mut id) = serde_json::from_str::<ServerIdentity>(&raw) {
            if !id.server_id.trim().is_empty() && build_server_config(&id).is_ok() {
                if let Ok(certs) = parse_certs(&id.cert_pem) {
                    let actual_fp = sha256_hex(certs[0].as_ref());
                    if id.fingerprint != actual_fp {
                        id.fingerprint = actual_fp;
                        let _ = save_identity(&id);
                    }
                    return Ok(id);
                }
            }
        }
    }
    let id = generate_identity(None)?;
    save_identity(&id)?;
    Ok(id)
}

/// Regenerates the TLS certificate (keeping `server_id` when available) and persists it.
pub fn regenerate() -> Result<ServerIdentity, String> {
    let existing_sid = fs::read_to_string(server_json_path())
        .ok()
        .and_then(|raw| serde_json::from_str::<ServerIdentity>(&raw).ok())
        .map(|id| id.server_id)
        .filter(|s| !s.trim().is_empty());
    let id = generate_identity(existing_sid)?;
    save_identity(&id)?;
    Ok(id)
}

/// Builds a `rustls::ServerConfig` using the `ring` crypto provider.
pub fn build_server_config(id: &ServerIdentity) -> Result<Arc<rustls::ServerConfig>, String> {
    let certs = parse_certs(&id.cert_pem)?;
    let key = parse_private_key(&id.key_pem)?;
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls protocol versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("rustls cert/key mismatch: {e}"))?;
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_ecdsa_p256_identity_and_fingerprint_matches_der() {
        let id = generate_identity(None).unwrap();
        assert_eq!(id.fingerprint.len(), 64);
        assert!(id.fingerprint.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        let certs = parse_certs(&id.cert_pem).unwrap();
        assert_eq!(sha256_hex(certs[0].as_ref()), id.fingerprint);
        assert!(build_server_config(&id).is_ok());
    }
}
