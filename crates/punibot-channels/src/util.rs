//! Helpers shared by the drivers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use punibot_core::channels::SendError;

/// Reconnect delay after `attempt` consecutive failures: 1, 2, 4 … 60 s.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(6)).min(60))
}

/// A file name that is safe on Windows and unique in `dir`. A long one loses
/// letters in front of its ending: without `.pdf` nothing knows how to read it.
pub fn unique_path(dir: &Path, name_hint: &str) -> PathBuf {
    let clean: String = name_hint
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let clean = clean.trim_matches('.');
    let clean = if clean.is_empty() { "file".to_string() } else { shortened(clean, 80) };
    let id = uuid::Uuid::new_v4().simple().to_string();
    dir.join(format!("{}_{clean}", &id[..8]))
}

/// At most `most` characters of a file name, with its ending ("tar.gz" too).
fn shortened(name: &str, most: usize) -> String {
    if name.chars().count() <= most {
        return name.to_string();
    }
    let ending = |n: &str| n.rfind('.').map(|i| n[i..].to_string()).filter(|e| (2..=12).contains(&e.chars().count())).unwrap_or_default();
    let mut end = ending(name);
    if !end.is_empty() {
        let before = ending(&name[..name.len() - end.len()]);
        if before.eq_ignore_ascii_case(".tar") {
            end = format!("{before}{end}");
        }
    }
    let stem: String = name[..name.len() - end.len()].chars().take(most - end.chars().count()).collect();
    format!("{}{end}", stem.trim_end_matches(['.', '_', '-']))
}

/// Longest a message waits, in all, for a platform that has had enough for now.
const PATIENCE: Duration = Duration::from_secs(90);

/// Does it again after the time the platform asked for. Only for answers that
/// say how long to wait (`retry_after`): nothing was sent then, so nothing can
/// come twice.
pub async fn patiently<T, F, Fut>(mut f: F) -> Result<T, SendError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, SendError>>,
{
    let mut left = PATIENCE;
    for _ in 0..8 {
        match f().await {
            Err(SendError { retry_after: Some(wait), .. }) if wait <= left => {
                // (Not at the very moment it said, and never without a pause.)
                let wait = (wait + Duration::from_millis(100)).max(Duration::from_millis(300));
                left = left.saturating_sub(wait);
                tokio::time::sleep(wait).await;
            }
            r => return r,
        }
    }
    f().await
}

/// Download `url` into `dir` (at most `max_bytes`). `auth` is sent as the
/// `Authorization` header when given.
pub async fn download(
    http: &reqwest::Client,
    url: &str,
    auth: Option<&str>,
    dir: &Path,
    name_hint: &str,
    max_bytes: u64,
) -> Result<PathBuf, String> {
    let mut req = http.get(url).timeout(Duration::from_secs(120));
    if let Some(a) = auth {
        req = req.header("Authorization", a);
    }
    let resp = req.send().await.map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {}", resp.status().as_u16()));
    }
    if resp.content_length().is_some_and(|n| n > max_bytes) {
        return Err(format!("file is larger than {max_bytes} bytes"));
    }
    let mut stream = resp.bytes_stream();
    let mut data = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("download failed: {e}"))?;
        data.extend_from_slice(&chunk);
        if data.len() as u64 > max_bytes {
            return Err(format!("file is larger than {max_bytes} bytes"));
        }
    }
    save_bytes(dir, name_hint, &data)
}

pub fn save_bytes(dir: &Path, name_hint: &str, data: &[u8]) -> Result<PathBuf, String> {
    let _ = std::fs::create_dir_all(dir);
    let path = unique_path(dir, name_hint);
    std::fs::write(&path, data).map_err(|e| format!("cannot save file: {e}"))?;
    Ok(path)
}

/// TLS for raw sockets (IMAP, SMTP): webpki roots, ring crypto.
pub fn tls_connector() -> tokio_rustls::TlsConnector {
    use tokio_rustls::rustls;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

/// The MIME type for a file name (for uploads).
pub fn mime_for(path: &Path) -> &'static str {
    match path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("ogg") | Some("oga") | Some("opus") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("md") | Some("log") => "text/plain",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

pub fn is_image(path: &Path) -> bool {
    mime_for(path).starts_with("image/")
}

/// A multipart file part read from disk.
pub fn file_part(path: &Path) -> Result<reqwest::multipart::Part, String> {
    let data = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
    reqwest::multipart::Part::bytes(data).file_name(name).mime_str(mime_for(path)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_file_name_keeps_its_ending() {
        let long = "Báo cáo tài chính hợp nhất quý bốn năm hai nghìn không trăm hai mươi sáu bản đã ký và đóng dấu";
        for (name, end) in [(format!("{long}.pdf"), ".pdf"), (format!("{long}.DOCX"), ".DOCX"), (format!("{long}.tar.gz"), ".tar.gz"), (long.to_string(), ""), ("ngắn.xlsx".into(), "ngắn.xlsx")] {
            let made = unique_path(Path::new("C:/x"), &name).file_name().unwrap().to_string_lossy().to_string();
            assert!(made.ends_with(end) && made.chars().count() <= 89, "{made}");
        }
        // What stands behind the last dot is no ending when it is a sentence.
        let odd = format!("v1.{}", "x".repeat(120));
        assert_eq!(shortened(&odd, 80).chars().count(), 80);
        assert!(unique_path(Path::new("C:/x"), "...").to_string_lossy().ends_with("_file"));
    }

    #[tokio::test]
    async fn waits_as_long_as_the_platform_asks() {
        let mut calls = 0;
        let r = patiently(|| {
            calls += 1;
            let n = calls;
            async move { if n < 3 { Err(SendError { message: "429".into(), retryable: true, retry_after: Some(Duration::from_millis(10)) }) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r.unwrap(), 3);
        // Other errors, and a wait nobody would sit through, come back at once.
        for wait in [None, Some(Duration::from_secs(600))] {
            let mut calls = 0;
            let r: Result<(), _> = patiently(|| {
                calls += 1;
                async move { Err(SendError { message: "no".into(), retryable: true, retry_after: wait }) }
            })
            .await;
            assert!(r.is_err() && calls == 1);
        }
    }
}
