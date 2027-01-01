//! Small questions to the model behind the scenes: a chat's title, what to
//! remember from it, a record for the journal. One call without tools; nothing
//! is shown, the use is counted, and when no answer comes the caller goes on
//! without it. The model is [`crate::config::utility_runtime`].

use serde_json::json;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

use crate::config::ResolvedModelRuntime;
use crate::model_limits;
use crate::providers::{sends_effort_none, stream_chat, ErrorKind, ProviderError, NO_EFFORT_NONE};
use crate::state::AppState;

pub struct Answer {
    pub text: String,
    /// It ended at the output limit, not where the model wanted to stop.
    pub cut: bool,
}

/// Asks and waits at most `within`. `source` is the name the use is counted
/// under (see the Usage page).
pub async fn ask(state: &AppState, rt: &ResolvedModelRuntime, source: &str, system: &str, user: &str, within: Duration) -> Result<Answer, String> {
    // The other models of a combo stand in here as well, those at rest last.
    let mut all = crate::config::stand_ins(&*state.config.read().await, rt);
    all[1..].iter_mut().for_each(|other| *other = crate::config::background_runtime(other, rt.max_tokens));
    all.sort_by_key(|rt| state.model_health.resting(rt));
    let mut last = String::new();
    for rt in &all {
        match ask_one(state, rt, source, system, user, within).await {
            Ok(a) => {
                state.model_health.record_success(rt);
                return Ok(a);
            }
            Err(e) => {
                // (Only what says something of the model itself: one that is too slow for
                // a title in a minute is none that the chat has to do without.)
                if matches!(e.kind, ErrorKind::Auth | ErrorKind::NoApiKey | ErrorKind::NoModel | ErrorKind::Quota | ErrorKind::RateLimited) {
                    state.model_health.record_failure(rt, &e);
                }
                last = e.message;
            }
        }
    }
    Err(last)
}

async fn ask_one(state: &AppState, rt: &ResolvedModelRuntime, source: &str, system: &str, user: &str, within: Duration) -> Result<Answer, ProviderError> {
    let started = Instant::now();
    let mut rt = rt.clone();
    let messages = [json!({ "role": "user", "content": user })];
    // Dropping the sender would count as the user's Stop.
    let (_go_on, cancel) = watch::channel(false);
    let call = async {
        let mut waits = 0;
        loop {
            let (tx, _) = mpsc::unbounded_channel();
            let err = match stream_chat(&state.http, &rt, system, &messages, &[], tx, cancel.clone()).await {
                Ok(r) => return Ok(r),
                Err(e) => e,
            };
            let none = sends_effort_none(&rt) && (err.refused_field() == Some("reasoning_effort") || err.gives_no_reason());
            if err.kind == ErrorKind::BadRequest && none && model_limits::learn_refused(&rt, NO_EFFORT_NONE) {
                // Only the word "none" is unknown there: the switch that turns
                // thinking off stays, and the next call knows it.
            } else if err.kind == ErrorKind::BadRequest && rt.reasoning_effort.is_some() {
                // A model without this setting: its own way is fine.
                rt.reasoning_effort = None;
            } else if err.retryable() && waits < 2 {
                waits += 1;
                tokio::time::sleep(err.retry_after.unwrap_or(Duration::from_secs(2)).min(Duration::from_secs(20))).await;
            } else {
                return Err(err);
            }
        }
    };
    let res = match tokio::time::timeout(within, call).await {
        Ok(r) => r,
        Err(_) => Err(ProviderError::new(ErrorKind::Timeout, say!("the model did not answer within {} s", "model không trả lời trong {} giây", within.as_secs()))),
    };
    let usage = res.as_ref().map_or_else(|e| e.spent.clone(), |r| r.usage.clone());
    let ms = started.elapsed().as_millis() as i64;
    let _ = state.db.lock().unwrap().record_usage(&rt.provider_name, &rt.model, source, usage.prompt_tokens, usage.completion_tokens, usage.cache_read_tokens, usage.cache_write_tokens, res.is_err(), ms);
    res.map(|r| {
        let (text, open) = without_thinking(&r.content);
        Answer { text, cut: open || r.finish_reason == "length" }
    })
}

/// The answer without thoughts written as `<think>…</think>`; true when they
/// never end.
fn without_thinking(text: &str) -> (String, bool) {
    if let Some((_, rest)) = text.rsplit_once("</think>") {
        return (rest.trim().to_string(), false);
    }
    if text.trim_start().starts_with("<think>") {
        return (String::new(), true);
    }
    (text.trim().to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thoughts_are_no_answer() {
        assert_eq!(without_thinking("<think>hm {\"a\"}</think>\n Title "), ("Title".into(), false));
        // Templates that swallow the opening tag.
        assert_eq!(without_thinking("hm\n</think>Title"), ("Title".into(), false));
        assert_eq!(without_thinking("<think>still"), (String::new(), true));
        assert_eq!(without_thinking(" Plain "), ("Plain".into(), false));
    }
}
