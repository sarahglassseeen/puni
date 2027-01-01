//! Video jobs shared by the OpenAI (`/v1/videos`) and Gemini
//! (`:predictLongRunning`) routes: one at a time, kept an hour after they
//! finish, at most 20 finished ones.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::gemini_web::{self as gw, Aspect, MediaError};

const MAX_PROMPT_BYTES: usize = 8000;
const KEEP_FINISHED: usize = 20;
const RETENTION_SECS: i64 = 3600;
/// Seconds a video usually takes (for the progress estimate).
const EXPECTED_SECS: f64 = 90.0;

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub prompt: String,
    pub model: String,
    pub aspect: Aspect,
    /// "in_progress" | "completed" | "failed".
    pub status: &'static str,
    pub created_at: i64,
    started: Instant,
    pub completed_at: Option<i64>,
    pub conversation_id: String,
    pub video: Option<gw::Video>,
    pub data: Arc<Vec<u8>>,
    pub error: Option<MediaError>,
    pub message: String,
}

impl Job {
    pub fn size(&self) -> String {
        match &self.video {
            Some(v) if v.width > 0 && v.height > 0 => format!("{}x{}", v.width, v.height),
            _ => self.aspect.size().into(),
        }
    }

    pub fn progress(&self) -> i64 {
        match self.status {
            "completed" => 100,
            "failed" => 0,
            _ => ((self.started.elapsed().as_secs_f64() * 100.0 / EXPECTED_SECS) as i64).min(95),
        }
    }

    pub fn seconds(&self) -> String {
        match &self.video {
            Some(v) if v.duration > 0.0 => (v.duration.round() as i64).to_string(),
            _ => "8".into(),
        }
    }

    pub fn expires_at(&self) -> Option<i64> {
        self.completed_at.map(|t| t + RETENTION_SECS)
    }

    pub fn mime(&self) -> String {
        self.video.as_ref().map(|v| v.mime.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| "video/mp4".into())
    }
}

static JOBS: LazyLock<Mutex<HashMap<String, Job>>> = LazyLock::new(Default::default);

fn prune(map: &mut HashMap<String, Job>) {
    let now = chrono::Utc::now().timestamp();
    map.retain(|_, j| j.completed_at.is_none_or(|t| now - t < RETENTION_SECS));
    while map.values().filter(|j| j.completed_at.is_some()).count() > KEEP_FINISHED {
        let oldest = map.values().filter(|j| j.completed_at.is_some()).min_by_key(|j| j.completed_at).map(|j| j.id.clone());
        match oldest {
            Some(id) => {
                map.remove(&id);
            }
            None => break,
        }
    }
}

fn not_found() -> MediaError {
    MediaError::new("not_found", "video job not found")
}

/// Check the request, then start the job in the background.
pub async fn start(client: gw::Client, prompt: &str, model: &str, aspect: Aspect, timeout: Duration) -> Result<Job, MediaError> {
    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(MediaError::new("invalid_request", "prompt is required"));
    }
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(MediaError::new("invalid_request", "prompt must be at most 8000 bytes"));
    }
    let lower = model.trim().trim_start_matches("models/").to_lowercase();
    let model = if lower.starts_with("sora") || lower.starts_with("veo") { String::new() } else { model.trim().to_string() };
    let resolved = client.resolve(&model).await.map_err(|e| MediaError::new(if e.kind == crate::providers::ErrorKind::BadRequest { "invalid_request" } else { "upstream_error" }, e.message))?;
    let job = {
        let mut map = JOBS.lock().unwrap();
        prune(&mut map);
        if map.values().any(|j| j.status == "in_progress") {
            return Err(MediaError::new("busy", "a video is already being generated; wait for it to finish"));
        }
        let job = Job {
            id: uuid::Uuid::new_v4().simple().to_string(),
            prompt: prompt.clone(),
            model: resolved.0.id.clone(),
            aspect,
            status: "in_progress",
            created_at: chrono::Utc::now().timestamp(),
            started: Instant::now(),
            completed_at: None,
            conversation_id: String::new(),
            video: None,
            data: Arc::new(Vec::new()),
            error: None,
            message: String::new(),
        };
        map.insert(job.id.clone(), job.clone());
        job
    };
    let id = job.id.clone();
    let model = job.model.clone();
    tokio::spawn(async move {
        let result = client.generate_video(&prompt, &model, aspect, timeout).await;
        let mut map = JOBS.lock().unwrap();
        let Some(j) = map.get_mut(&id) else { return };
        j.completed_at = Some(chrono::Utc::now().timestamp());
        match result {
            Ok(r) => {
                j.status = "completed";
                j.conversation_id = r.conversation_id;
                j.data = Arc::new(r.data);
                j.video = Some(r.video);
                j.message = r.text;
                if !r.model.is_empty() {
                    j.model = r.model;
                }
            }
            Err(e) => {
                j.status = "failed";
                j.message = e.provider_message.clone();
                j.error = Some(e);
            }
        }
    });
    Ok(job)
}

pub fn get(id: &str) -> Result<Job, MediaError> {
    let mut map = JOBS.lock().unwrap();
    prune(&mut map);
    map.get(id).cloned().ok_or_else(not_found)
}

pub fn content(id: &str) -> Result<Job, MediaError> {
    let j = get(id)?;
    if j.status != "completed" {
        return Err(MediaError::new("not_ready", "video is not ready"));
    }
    Ok(j)
}

/// Newest first.
pub fn list() -> Vec<Job> {
    let mut map = JOBS.lock().unwrap();
    prune(&mut map);
    let mut v: Vec<Job> = map.values().cloned().collect();
    v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.started.cmp(&a.started)));
    v
}

pub fn delete(id: &str) -> Result<(), MediaError> {
    let mut map = JOBS.lock().unwrap();
    match map.get(id) {
        None => Err(not_found()),
        Some(j) if j.status == "in_progress" => Err(MediaError::new("not_ready", "video is not ready")),
        Some(_) => {
            map.remove(id);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gemini_api::http::{Reply, Request};
    use crate::gemini_api::{gemini, Api, Settings};

    #[tokio::test]
    async fn a_finished_video_lies_where_the_client_asked() {
        let (state, _chat, root) = crate::ask_user::tests::state_with_chat();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let now = chrono::Utc::now().timestamp();
        let job = Job {
            id: id.clone(),
            prompt: "a fox".into(),
            model: "veo".into(),
            aspect: Aspect::default(),
            status: "completed",
            created_at: now,
            started: Instant::now(),
            completed_at: Some(now),
            conversation_id: String::new(),
            video: None,
            data: Arc::new(Vec::new()),
            error: None,
            message: String::new(),
        };
        JOBS.lock().unwrap().insert(id.clone(), job);
        for (host, asked, base) in [
            // Until 0.7.2 this one was sent to its own machine.
            ("0.0.0.0", Some("192.168.1.7:4981"), "http://192.168.1.7:4981"),
            ("0.0.0.0", Some("my-pc:4981"), "http://my-pc:4981"),
            ("::", Some("[fd00::7]:4981"), "http://[fd00::7]:4981"),
            // One that names no place, and a server only this PC reaches.
            ("0.0.0.0", None, "http://127.0.0.1:4981"),
            ("0.0.0.0", Some("evil.example/x?"), "http://127.0.0.1:4981"),
            ("127.0.0.1", Some("other:4981"), "http://127.0.0.1:4981"),
            ("::1", Some("other:4981"), "http://[::1]:4981"),
        ] {
            let settings = Settings { enabled: true, host: host.into(), ..Settings::default() };
            let api = Arc::new(Api { state: state.clone(), settings, limiter: Default::default(), client: Default::default() });
            let headers = asked.iter().map(|h| ("host".to_string(), h.to_string())).collect();
            let req = Request { method: "GET".into(), headers, ..Default::default() };
            let Some(Reply::Full { status: 200, body, .. }) = gemini::route(&api, &req, &format!("/models/veo/operations/{id}")).await else { panic!("no operation") };
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let uri = v.pointer("/response/generateVideoResponse/generatedSamples/0/video/uri").and_then(|u| u.as_str()).unwrap();
            assert_eq!(uri, format!("{base}/gemini/v1beta/files/{id}:download?alt=media"));
        }
        JOBS.lock().unwrap().remove(&id);
        let _ = std::fs::remove_dir_all(root);
    }
}
