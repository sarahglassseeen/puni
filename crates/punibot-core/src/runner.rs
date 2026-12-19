//! One model call with recovery. What went wrong decides what happens:
//!
//! - a hiccup (network, overload, a short rate limit): the same model again
//!   after a pause, as long as the provider says when it says so;
//! - a request the provider does not take (an unknown field, too much output,
//!   reasoning it cannot verify): the request is changed and sent at once, and
//!   what was learned is kept (`model_limits`);
//! - an allowance that is used up, a wrong key, a missing model: the next
//!   model of the fallback chain;
//! - a conversation that is too long: back to the caller, who shortens it.
//!
//! A reply can fail too: empty, only reasoning, cut off in the middle of a
//! sentence or of a tool call. Those are asked for again or continued.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};

use crate::config::{resolve_for_chat, Config, ResolvedModelRuntime};
use crate::model_errors::Limit;
use crate::model_limits;
use crate::providers::{stream_chat, ErrorKind, LlmResponse, LlmUsage, ProviderError, StreamChunk};
use crate::sieve::Sieve;

const MAX_PERSISTENT_IDENTICAL: u32 = 10;
const MAX_EMPTY_RETRIES: u32 = 2;
const MAX_LENGTH_CONTINUATIONS: u32 = 4;
const FAILURES_BEFORE_REST: u32 = 3;
const REST: Duration = Duration::from_secs(60);
/// A pause longer than this goes to the next model, if there is one.
const LONG_WAIT: Duration = Duration::from_secs(20);
/// And longer than this is not worth waiting for at all.
const LONGEST_WAIT: Duration = Duration::from_secs(300);

const CONTINUE_LENGTH: &str = "Your previous reply was cut off by the output limit. Continue exactly where it stopped, without repeating anything.";
const CONTINUE_CUT: &str = "The connection broke while you were answering. Continue exactly where your reply stopped, without repeating anything.";
const ANSWER_NOW: &str = "Your turn ended without a reply. Go on from here: take the next step, or write the answer now if the work is done. Do not repeat finished work.";
const STOPPED_REPEATING: &str = "Your previous reply got stuck repeating one passage and was stopped. Go back to the request: take the next step or write the answer, without that passage and without repeating finished work.";
const ANSWER_AFTER_THINKING: &str = "You thought about it but wrote no reply. Write the answer now, or make the tool call you were planning.";

/// How the models are doing, shared by every turn: one that keeps failing, or
/// whose allowance is used up, is left alone for a while.
#[derive(Default)]
pub struct ModelHealth {
    inner: Mutex<HashMap<String, (u32, Option<Instant>)>>,
}

fn model_key(rt: &ResolvedModelRuntime) -> String {
    format!("{}:{}", rt.provider_name, rt.model)
}

impl ModelHealth {
    fn resting(&self, rt: &ResolvedModelRuntime) -> bool {
        let map = self.inner.lock().unwrap();
        map.get(&model_key(rt)).and_then(|(_, until)| *until).is_some_and(|u| Instant::now() < u)
    }

    fn record_failure(&self, rt: &ResolvedModelRuntime, err: &ProviderError) {
        let rest = match err.kind {
            // As long as the provider says; the chat stays with the other
            // model meanwhile, which also keeps that model's prompt cache.
            ErrorKind::RateLimited => Some(err.retry_after.unwrap_or(REST).clamp(Duration::from_secs(5), Duration::from_secs(3600))),
            ErrorKind::Quota => Some(err.retry_after.unwrap_or(Duration::from_secs(600)).clamp(REST, Duration::from_secs(6 * 3600))),
            _ => None,
        };
        let mut map = self.inner.lock().unwrap();
        let entry = map.entry(model_key(rt)).or_insert((0, None));
        entry.0 += 1;
        let rest = rest.or((entry.0 >= FAILURES_BEFORE_REST).then_some(REST));
        if let Some(d) = rest {
            *entry = (0, Some(Instant::now() + d));
        }
    }

    fn record_success(&self, rt: &ResolvedModelRuntime) {
        self.inner.lock().unwrap().remove(&model_key(rt));
    }

    /// The settings changed (a new key, a top-up): every model gets a new chance.
    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

/// The models to try, in order: the chosen preset, then `fallbackModels`,
/// then any other preset named in `modelCallOrder`.
pub fn model_chain(cfg: &Config, preset: Option<&str>) -> Vec<ResolvedModelRuntime> {
    model_chain_for(cfg, preset, None)
}

/// [`model_chain`] for a chat that chose its own thinking level
/// ([`crate::effort`]; `None` is Auto): every model of the chain thinks at the
/// level nearest to it that it takes, and one that takes none as it would.
pub fn model_chain_for(cfg: &Config, preset: Option<&str>, effort: Option<&str>) -> Vec<ResolvedModelRuntime> {
    let defaults = &cfg.agents.defaults;
    let mut chain = vec![resolve_for_chat(cfg, preset, effort)];
    let mut candidates: Vec<ResolvedModelRuntime> = Vec::new();
    for fb in &defaults.fallback_models {
        if let Some(name) = fb.as_str() {
            if defaults.model_presets.contains_key(name) {
                candidates.push(resolve_for_chat(cfg, Some(name), effort));
            }
        } else if let Some(model) = fb.get("model").and_then(Value::as_str) {
            let mut c = cfg.clone();
            c.agents.defaults.model_preset = None;
            c.agents.defaults.model = model.to_string();
            c.agents.defaults.provider = fb.get("provider").and_then(Value::as_str).unwrap_or("auto").to_string();
            let mut rt = resolve_for_chat(&c, None, effort);
            rt.preset_name = format!("fallback:{model}");
            candidates.push(rt);
        }
    }
    for name in &defaults.model_call_order {
        if defaults.model_presets.contains_key(name) {
            candidates.push(resolve_for_chat(cfg, Some(name), effort));
        }
    }
    for c in candidates {
        if !chain.iter().any(|x| x.provider_name == c.provider_name && x.model == c.model) {
            chain.push(c);
        }
    }
    chain
}

/// 1, 2, 4, 8 … seconds, a little more or less so that many clients do not
/// come back at the same moment.
fn pause(attempt: u32) -> Duration {
    let base = (1u64 << attempt.min(6)).min(60) as f64;
    let dice = uuid::Uuid::new_v4().as_bytes()[0] as f64 / 255.0;
    Duration::from_secs_f64(base * (0.85 + 0.3 * dice))
}

/// Sleeps unless cancelled first; returns false when cancelled.
async fn sleep_or_cancel(d: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        biased;
        _ = crate::providers::stopped(cancel_rx) => false,
        _ = tokio::time::sleep(d) => true,
    }
}

fn short_error(err: &ProviderError) -> String {
    let first: String = err.message.lines().next().unwrap_or("").chars().take(160).collect();
    match err.kind {
        ErrorKind::RateLimited => say!("Rate limited ({first})", "Bị giới hạn số lần gọi ({first})"),
        ErrorKind::Server => say!("Server error ({first})", "Máy chủ model gặp lỗi ({first})"),
        ErrorKind::Quota => say!("Allowance used up ({first})", "Hết hạn mức ({first})"),
        ErrorKind::Auth => say!("Key or sign-in refused ({first})", "Khóa hoặc đăng nhập bị từ chối ({first})"),
        ErrorKind::NoModel => say!("Model not available ({first})", "Không dùng được model này ({first})"),
        ErrorKind::Refused => say!("Declined by the model's safety filter", "Bộ lọc an toàn của model từ chối"),
        _ => first,
    }
}

pub fn model_label(rt: &ResolvedModelRuntime) -> String {
    if rt.preset_name.is_empty() || rt.preset_name == "default" {
        rt.model.clone()
    } else {
        rt.preset_name.clone()
    }
}

/// What every attempt needs.
struct Call<'a> {
    http: &'a reqwest::Client,
    persistent: bool,
    /// Another model is there when this one fails.
    others: bool,
    system_prompt: &'a str,
    tools: &'a [Value],
    chunk_tx: &'a mpsc::UnboundedSender<StreamChunk>,
}

impl Call<'_> {
    fn notice(&self, text: String) {
        let _ = self.chunk_tx.send(StreamChunk::Notice(text));
    }

    /// What was streamed is thrown away: the reply comes again.
    fn reset(&self) {
        let _ = self.chunk_tx.send(StreamChunk::Reset);
    }
}

/// Reasoning of earlier calls that this provider does not accept back.
fn drop_replay(messages: &mut [Value]) -> bool {
    let mut any = false;
    for m in messages.iter_mut() {
        let Some(o) = m.as_object_mut() else { continue };
        for k in ["thinking_blocks", "reasoning_items", "reasoning_details"] {
            any |= o.remove(k).is_some();
        }
    }
    any
}

/// Changes the request after an error that says what is wrong with it.
/// Returns false when there is nothing to change.
fn repair(call: &Call, rt: &mut ResolvedModelRuntime, messages: &mut Vec<Value>, err: &ProviderError) -> bool {
    match err.kind {
        ErrorKind::OutputCap => {
            let now = if rt.max_tokens == 0 { u32::MAX } else { rt.max_tokens };
            let next = match err.limit {
                Some(Limit::Output(n)) => {
                    model_limits::learn_output(rt, n);
                    n.min(u32::MAX as u64) as u32
                }
                Some(Limit::Room(n)) => n.saturating_sub(64).min(u32::MAX as u64) as u32,
                // No number given: half of it.
                _ if rt.max_tokens > 2_048 => rt.max_tokens / 2,
                _ => return false,
            };
            if next >= now || next < 256 {
                return false;
            }
            rt.max_tokens = next;
            true
        }
        ErrorKind::BadRequest | ErrorKind::Other | ErrorKind::Server if err.replay_rejected() => drop_replay(messages),
        ErrorKind::BadRequest => {
            let Some(field) = err.refused_field() else { return false };
            // The chat's own level, not the field, is what the model does not
            // take: back to the preset's level, and that level is not offered
            // for this model any more (`providers::effort_levels`).
            if rt.chat_effort && matches!(field, "reasoning_effort" | "reasoning" | "output_config" | "thinking" | "thinking.enabled" | "thinking.disabled" | "enable_thinking" | "reasoning_split") {
                let level = rt.reasoning_effort.clone().unwrap_or_default();
                model_limits::learn_refused(rt, &format!("effort:{level}"));
                rt.reasoning_effort = rt.preset_effort.clone();
                rt.chat_effort = false;
                call.notice(say!(
                    "{} does not take the thinking level \"{level}\": it thinks at its own setting",
                    "{} không nhận mức suy luận \"{level}\": dùng mức của model",
                    model_label(rt)
                ));
                return true;
            }
            if !model_limits::learn_refused(rt, field) {
                return false;
            }
            match field {
                "tools" => call.notice(say!("{} takes no tools: it can only talk here", "{} không dùng được công cụ: ở đây nó chỉ trò chuyện được", model_label(rt))),
                "images" => call.notice(say!("{} does not see pictures: they were left out", "{} không xem được ảnh: đã bỏ ảnh khỏi yêu cầu", model_label(rt))),
                _ => {}
            }
            true
        }
        _ => false,
    }
}

/// What the model read last: the results and messages since its own last words.
fn just_read(messages: &[Value]) -> String {
    let from = messages.iter().rposition(|m| m["role"] == "assistant").map_or(0, |i| i + 1);
    messages[from..].iter().map(|m| match &m["content"] {
        Value::String(s) => s.clone(),
        v => v.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }).collect::<Vec<_>>().join("\n")
}

/// One model until it answers, with pauses between the attempts.
async fn call_one(call: &Call<'_>, rt: &mut ResolvedModelRuntime, messages: &[Value], cancel_rx: &mut watch::Receiver<bool>) -> Result<LlmResponse, ProviderError> {
    let mut messages = std::borrow::Cow::Borrowed(messages);
    let (mut attempt, mut identical, mut repairs) = (0u32, 0u32, 0u32);
    let mut last_msg = String::new();
    loop {
        let (tx, rx) = mpsc::unbounded_channel::<StreamChunk>();
        let stuck = Arc::new(Notify::new());
        let sieve = tokio::spawn(Sieve::new(call.chunk_tx.clone(), stuck.clone()).run(rx));
        // Stopped by the user, or because the reply only repeats itself.
        let (stop, stop_rx) = watch::channel(false);
        let res = {
            let mut chat = std::pin::pin!(stream_chat(call.http, rt, call.system_prompt, &messages, call.tools, tx, stop_rx));
            let mut stopping = false;
            loop {
                tokio::select! {
                    r = &mut chat => break r,
                    _ = crate::providers::stopped(cancel_rx), if !stopping => stopping = true,
                    _ = stuck.notified(), if !stopping => stopping = true,
                }
                let _ = stop.send(true);
            }
        };
        let Ok(sieve) = sieve.await else { return Err(ProviderError::new(ErrorKind::Other, "The reply could not be read.")) };
        let streamed = sieve.streamed;
        let err = match res {
            Ok(mut r) => {
                // The bridge to Gemini's web app has its own form of calls.
                if rt.backend != "gemini_web" {
                    sieve.settle(&mut r, call.tools, &just_read(&messages));
                }
                return Ok(r);
            }
            Err(e) if e.kind == ErrorKind::Cancelled && !*cancel_rx.borrow() => match sieve.stuck_reply() {
                Some(r) => return Ok(r),
                None => e,
            },
            Err(e) => e,
        };
        if err.kind == ErrorKind::Cancelled || *cancel_rx.borrow() {
            return Err(ProviderError::cancelled());
        }
        if repairs < 8 && repair(call, rt, messages.to_mut(), &err) {
            repairs += 1;
            if streamed {
                call.reset();
            }
            continue;
        }
        if let (ErrorKind::Overflow, Some(Limit::Window(n))) = (err.kind, err.limit) {
            model_limits::learn_window(rt, n);
        }
        if !err.retryable() {
            return Err(err);
        }
        if err.message == last_msg {
            identical += 1;
        } else {
            identical = 1;
            last_msg = err.message.clone();
        }
        let most = match err.kind {
            _ if call.persistent => u32::MAX,
            // A silent model has cost minutes already.
            ErrorKind::Timeout => !call.others as u32,
            ErrorKind::RateLimited if call.others => 1,
            _ if call.others => 2,
            _ => 5,
        };
        let longest = if call.persistent { Duration::from_secs(3600) } else if call.others { LONG_WAIT } else { LONGEST_WAIT };
        if attempt >= most || (call.persistent && identical >= MAX_PERSISTENT_IDENTICAL) || err.retry_after.is_some_and(|w| w > longest) {
            return Err(err);
        }
        let delay = match err.retry_after {
            // Not before the provider said, and not at the very moment it said.
            Some(w) => w + pause(0) / 4,
            None => pause(attempt),
        };
        attempt += 1;
        if streamed {
            call.reset();
        }
        let secs = delay.as_secs_f64().round().max(1.0);
        call.notice(say!("{} — retrying in {secs} s (attempt {attempt})", "{} — thử lại sau {secs} giây (lần {attempt})", short_error(&err)));
        if !sleep_or_cancel(delay, cancel_rx).await {
            return Err(ProviderError::cancelled());
        }
    }
}

/// The rest of a reply: its words belong to the reply, its prompt was paid for
/// once more.
fn add_usage(total: &mut LlmResponse, r: &LlmResponse) {
    total.usage.completion_tokens += r.usage.completion_tokens;
    total.usage.cache_write_tokens += r.usage.cache_write_tokens;
    total.spent.add(&LlmUsage { completion_tokens: 0, cache_write_tokens: 0, ..r.usage.clone() });
}

/// Appends a continuation without the words it repeats from the end of `text`.
fn join(text: &mut String, more: &str) {
    let tail_from = text.char_indices().rev().nth(400).map_or(0, |(i, _)| i);
    let tail = &text[tail_from..];
    let repeated = tail
        .char_indices()
        .map(|(i, _)| &tail[i..])
        .find(|s| s.chars().count() >= 12 && more.starts_with(s))
        .map_or(0, str::len);
    text.push_str(&more[repeated..]);
}

/// Servers that never say that a reply is complete.
static NO_END: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn never_ends(rt: &ResolvedModelRuntime) -> bool {
    NO_END.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|s| s.contains(&rt.api_base))
}

/// The arguments of the last call are complete JSON.
fn calls_complete(r: &LlmResponse) -> bool {
    r.tool_calls.last().is_none_or(|c| c.arguments.trim().is_empty() || serde_json::from_str::<Value>(&c.arguments).is_ok())
}

/// A chat's own level that this model refused before (`repair` learned it):
/// the preset's level from the start. A turn resolves its models once, and
/// `repair` changes only the copy of one call, so without this every later
/// call of the turn would be refused, repaired and told about again.
fn drop_refused_effort(rt: &mut ResolvedModelRuntime) {
    if rt.chat_effort && rt.reasoning_effort.as_deref().is_some_and(|l| model_limits::refused(rt).contains(&format!("effort:{l}"))) {
        rt.reasoning_effort = rt.preset_effort.clone();
        rt.chat_effort = false;
    }
}

/// One model until there is a reply worth having: asks again for empty ones,
/// with more room for cut tool calls, and puts cut texts together.
async fn call_model(call: &Call<'_>, rt: &ResolvedModelRuntime, messages: &[Value], cancel_rx: &mut watch::Receiver<bool>) -> Result<LlmResponse, ProviderError> {
    let mut rt = rt.clone();
    drop_refused_effort(&mut rt);
    let (mut empties, mut broken, mut loops) = (0u32, 0u32, 0u32);
    // For this call only: never stored, gone with the next request.
    let mut nudge: Option<&str> = None;
    let mut spent = LlmUsage::default();
    let mut resp = loop {
        let with_nudge;
        let msgs: &[Value] = match nudge {
            Some(text) => {
                with_nudge = [messages, &[json!({ "role": "user", "content": text })]].concat();
                &with_nudge
            }
            None => messages,
        };
        let mut r = call_one(call, &mut rt, msgs, cancel_rx).await?;
        if r.cut && never_ends(&rt) {
            r.cut = false;
        }
        if r.finish_reason == "refusal" && r.content.trim().is_empty() && r.tool_calls.is_empty() {
            return Err(ProviderError::new(ErrorKind::Refused, say!("The model declined without an answer.", "Model từ chối và không trả lời.")));
        }
        if r.finish_reason == "loop" || (r.finish_reason == "length" && crate::stream_text::repeats_itself(&r.content)) {
            loops += 1;
            if loops == 1 {
                nudge = Some(STOPPED_REPEATING);
                spent.add(&r.usage);
                call.reset();
                call.notice(say!("The model got stuck repeating itself — asking again", "Model bị lặp đi lặp lại một đoạn — đang hỏi lại"));
                continue;
            }
            call.notice(say!("The model keeps repeating itself; its reply was cut short", "Model vẫn lặp lại một đoạn; câu trả lời bị dừng ở đó"));
            r.finish_reason = "stop".into();
            break r;
        }
        let limit = r.finish_reason == "length";
        if !r.tool_calls.is_empty() {
            if !(limit || r.cut) {
                break r;
            }
            if calls_complete(&r) {
                r.finish_reason = "tool_calls".into();
                break r;
            }
            // The last call is half a call. With more room it may come whole;
            // else the model is told to do it in smaller steps.
            broken += 1;
            let roomier = if limit && !rt.background { model_limits::larger_output(&rt) } else { None };
            if broken <= 2 && (r.cut || roomier.is_some()) {
                if let Some(n) = roomier {
                    rt.max_tokens = n;
                }
                spent.add(&r.usage);
                call.reset();
                call.notice(say!("The model's step was cut off before it was complete — asking again", "Bước làm của model bị cắt giữa chừng — đang hỏi lại"));
                continue;
            }
            r.finish_reason = "length".into();
            break r;
        }
        if !r.content.trim().is_empty() {
            break r;
        }
        // Nothing to show. Thinking may have eaten all the room. A call behind
        // the scenes is told to stop thinking instead of being given more.
        if limit {
            if rt.background && crate::providers::thinking_switch(&rt) && rt.reasoning_effort.as_deref() != Some("none") {
                rt.reasoning_effort = Some("none".into());
            } else if rt.background {
                // No switch: a little more room, once, never the model's whole output.
                if let Some(n) = model_limits::larger_output(&rt) {
                    rt.max_tokens = n.min(rt.max_tokens.saturating_mul(4)).max(rt.max_tokens);
                }
            } else if let Some(n) = model_limits::larger_output(&rt) {
                rt.max_tokens = n;
            } else if rt.reasoning_effort.as_deref() != Some("low") {
                rt.reasoning_effort = Some("low".into());
            }
        }
        if empties >= if rt.background { 1 } else { MAX_EMPTY_RETRIES } {
            break r;
        }
        empties += 1;
        spent.add(&r.usage);
        // The first time as it is, then with a word about it.
        let thought = !r.reasoning.trim().is_empty();
        if empties > 1 || (thought && !limit) {
            nudge = Some(if thought { ANSWER_AFTER_THINKING } else { ANSWER_NOW });
        }
        if thought {
            call.reset();
        }
        call.notice(say!("The model returned an empty reply — asking again", "Model trả lời rỗng — đang hỏi lại"));
    };

    resp.spent = spent;

    let mut more = 0;
    let continuations = if rt.background { 1 } else { MAX_LENGTH_CONTINUATIONS };
    while (resp.finish_reason == "length" || resp.cut) && resp.tool_calls.is_empty() && !resp.content.trim().is_empty() && more < continuations {
        more += 1;
        let was_cut = resp.cut;
        let mut msgs = messages.to_vec();
        msgs.push(json!({ "role": "assistant", "content": resp.content }));
        msgs.push(json!({ "role": "user", "content": if was_cut { CONTINUE_CUT } else { CONTINUE_LENGTH } }));
        let next = match call_one(call, &mut rt, &msgs, cancel_rx).await {
            Ok(n) => n,
            Err(e) if e.kind == ErrorKind::Cancelled => return Err(e),
            // What is there already is better than an error.
            Err(_) => break,
        };
        join(&mut resp.content, &next.content);
        resp.reasoning.push_str(&next.reasoning);
        add_usage(&mut resp, &next);
        resp.tool_calls = next.tool_calls;
        resp.finish_reason = next.finish_reason;
        resp.replay = next.replay;
        resp.cut = next.cut;
        if was_cut && next.cut {
            // Twice in a row: this server just does not say when it is done.
            NO_END.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).insert(rt.api_base.clone());
            resp.cut = false;
        }
    }
    resp.cut = false;
    Ok(resp)
}

/// Calls the first healthy model in `chain`, falling back to the next one on
/// failure. Returns the response and the index in `chain` of the model used.
/// A conversation that is too long for a model comes back as `Overflow`, with
/// the index in `ProviderError::at`: the caller has to shorten it.
#[allow(clippy::too_many_arguments)]
pub async fn call_with_recovery(
    http: &reqwest::Client,
    health: &ModelHealth,
    chain: &[ResolvedModelRuntime],
    retry_mode: &str,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(LlmResponse, usize), ProviderError> {
    let mut last_err: Option<ProviderError> = None;
    let n = chain.len();
    for (idx, rt) in chain.iter().enumerate() {
        // A model at rest is skipped unless nothing else is left to try.
        if idx + 1 < n && health.resting(rt) {
            continue;
        }
        if let Some(prev) = &last_err {
            let _ = chunk_tx.send(StreamChunk::Reset);
            let _ = chunk_tx.send(StreamChunk::Notice(say!("{} — switching to {}", "{} — chuyển sang {}", short_error(prev), model_label(rt))));
        }
        let call = Call { http, persistent: retry_mode == "persistent", others: idx + 1 < n, system_prompt, tools, chunk_tx: &chunk_tx };
        match call_model(&call, rt, messages, &mut cancel_rx).await {
            Ok(resp) => {
                health.record_success(rt);
                return Ok((resp, idx));
            }
            Err(mut e) => {
                e.at = idx;
                if matches!(e.kind, ErrorKind::Cancelled | ErrorKind::Overflow | ErrorKind::TooLarge) {
                    return Err(e);
                }
                health.record_failure(rt, &e);
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| ProviderError::new(ErrorKind::Other, "No model is configured.")))
}

/// One question outside a chat (a checkpoint, a title, a judgement), with the
/// usual recovery and nobody watching the words arrive.
pub async fn ask(
    http: &reqwest::Client,
    health: &ModelHealth,
    chain: &[ResolvedModelRuntime],
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    cancel_rx: watch::Receiver<bool>,
) -> Result<(LlmResponse, usize), ProviderError> {
    let (tx, mut rx) = mpsc::unbounded_channel::<StreamChunk>();
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let r = call_with_recovery(http, health, chain, "standard", system_prompt, messages, tools, tx, cancel_rx).await;
    let _ = drain.await;
    r
}

/// [`ask`], with its use on the Usage page (as a call behind the scenes).
pub async fn ask_counted(
    state: &crate::state::AppState,
    chain: &[ResolvedModelRuntime],
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    cancel_rx: watch::Receiver<bool>,
) -> Result<(LlmResponse, usize), ProviderError> {
    ask_counted_as(state, "system", chain, system_prompt, messages, tools, cancel_rx).await
}

/// [`ask_counted`], with the use counted under `source` ("rules", "judge",
/// "compact" …) on the Usage page.
pub async fn ask_counted_as(
    state: &crate::state::AppState,
    source: &str,
    chain: &[ResolvedModelRuntime],
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    cancel_rx: watch::Receiver<bool>,
) -> Result<(LlmResponse, usize), ProviderError> {
    let started = Instant::now();
    let r = ask(&state.http, &state.model_health, chain, system_prompt, messages, tools, cancel_rx).await;
    let (mut u, at) = match &r {
        Ok((resp, i)) => (resp.usage.clone(), *i),
        Err(e) => (LlmUsage::default(), e.at),
    };
    if let Ok((resp, _)) = &r {
        u.add(&resp.spent);
    }
    if let Some(rt) = chain.get(at) {
        let _ = state.db.lock().unwrap().record_usage(&rt.provider_name, &rt.model, source, u.prompt_tokens, u.completion_tokens, u.cache_read_tokens, u.cache_write_tokens, r.is_err(), started.elapsed().as_millis() as i64);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolve_model_runtime;

    #[test]
    fn chain_dedups_and_follows_fallbacks() {
        let mut cfg = Config::default();
        let mk = |m: &str| crate::config::ModelPresetConfig { model: m.into(), provider: "openai".into(), ..Default::default() };
        cfg.agents.defaults.model_presets.insert("a".into(), mk("m-a"));
        cfg.agents.defaults.model_presets.insert("b".into(), mk("m-b"));
        cfg.agents.defaults.model_preset = Some("a".into());
        cfg.agents.defaults.fallback_models = vec![json!("b"), json!("a"), json!({"model": "m-c", "provider": "openai"})];
        cfg.agents.defaults.model_call_order = vec!["b".into()];
        let chain = model_chain(&cfg, None);
        let models: Vec<&str> = chain.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(models, vec!["m-a", "m-b", "m-c"]);
    }

    #[test]
    fn the_chat_effort_goes_to_every_model_of_the_chain_as_far_as_it_fits() {
        let mut cfg = Config::default();
        let mk = |m: &str, p: &str| crate::config::ModelPresetConfig { model: m.into(), provider: p.into(), ..Default::default() };
        cfg.agents.defaults.model_presets.insert("main".into(), mk("gpt-5.2", "openai"));
        cfg.agents.defaults.model_presets.insert("plain".into(), mk("gpt-4.1", "openai"));
        cfg.agents.defaults.model_presets.insert("claude".into(), mk("claude-opus-4.6", "anthropic"));
        cfg.agents.defaults.model_preset = Some("main".into());
        cfg.agents.defaults.fallback_models = vec![json!("plain"), json!({"model": "claude-opus-4.6", "provider": "anthropic"})];
        let effort = |chain: &[ResolvedModelRuntime]| chain.iter().map(|r| (r.model.clone(), r.reasoning_effort.clone(), r.chat_effort)).collect::<Vec<_>>();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            effort(&model_chain_for(&cfg, None, Some("xhigh"))),
            [("gpt-5.2".into(), s("xhigh"), true), ("gpt-4.1".into(), None, false), ("claude-opus-4.6".into(), s("xhigh"), true)],
            "each model thinks at the nearest level it takes; one that takes none as it would"
        );
        assert_eq!(effort(&model_chain_for(&cfg, None, None)), effort(&model_chain(&cfg, None)));
        assert!(model_chain(&cfg, None).iter().all(|r| r.reasoning_effort.is_none() && !r.chat_effort));
    }

    #[test]
    fn a_level_the_model_refuses_falls_back_to_the_preset() {
        let mut c = Config::default();
        c.agents.defaults.provider = "box".into();
        c.agents.defaults.model = "gpt-5.2".into();
        c.agents.defaults.reasoning_effort = Some("high".into());
        // A host of its own: what is learned here stays here.
        let base = format!("https://effort-{}.example/v1", uuid::Uuid::new_v4().simple());
        c.providers.insert("box".into(), crate::config::ProviderConfig { api_key: Some("k".into()), api_base: Some(base), ..Default::default() });
        let mut rt = resolve_for_chat(&c, None, Some("xhigh"));
        assert_eq!((rt.reasoning_effort.as_deref(), rt.chat_effort), (Some("xhigh"), true));
        // What the turn's chain holds: `repair` changes only the copy of one call.
        let held = rt.clone();
        let http = reqwest::Client::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let call = Call { http: &http, persistent: false, others: false, system_prompt: "", tools: &[], chunk_tx: &tx };
        let body = json!({"error": {"message": "Unsupported value: 'reasoning_effort' does not support 'xhigh' with this model. Supported values are: 'low', 'medium', and 'high'.", "type": "invalid_request_error", "param": "reasoning_effort", "code": "unsupported_value"}}).to_string();
        let err = ProviderError { body: body.clone(), ..ProviderError::new(ErrorKind::BadRequest, "Unsupported value") };
        assert!(repair(&call, &mut rt, &mut Vec::new(), &err));
        assert_eq!((rt.reasoning_effort.as_deref(), rt.chat_effort), (Some("high"), false), "the preset's own level");
        let refused = model_limits::refused(&rt);
        assert!(refused.contains("effort:xhigh") && !refused.contains("reasoning_effort"), "{refused:?}");
        assert!(matches!(rx.try_recv(), Ok(StreamChunk::Notice(n)) if n.contains("xhigh")));
        // Not offered for this model any more: the next turn asks for the nearest one.
        assert!(!crate::providers::effort_levels(&rt).contains(&"xhigh"));
        assert_eq!(resolve_for_chat(&c, None, Some("xhigh")).reasoning_effort.as_deref(), Some("high"));
        // The later calls of the same turn start at the preset's level: not
        // refused, repaired and told about once more for every call.
        let mut later = held.clone();
        drop_refused_effort(&mut later);
        assert_eq!((later.reasoning_effort.as_deref(), later.chat_effort), (Some("high"), false));
        let mut low = resolve_for_chat(&c, None, Some("low"));
        drop_refused_effort(&mut low);
        assert_eq!((low.reasoning_effort.as_deref(), low.chat_effort), (Some("low"), true), "a level the model takes stays");
        // Refused again at the preset's own level: then the field goes, as before.
        assert!(repair(&call, &mut rt, &mut Vec::new(), &err));
        assert!(model_limits::refused(&rt).contains("reasoning_effort"));
    }

    #[test]
    fn a_failing_model_gets_a_rest() {
        let h = ModelHealth::default();
        let rt = resolve_model_runtime(&Config::default(), None);
        let e = ProviderError::new(ErrorKind::Server, "x");
        for _ in 0..FAILURES_BEFORE_REST {
            assert!(!h.resting(&rt));
            h.record_failure(&rt, &e);
        }
        assert!(h.resting(&rt));
        h.record_success(&rt);
        assert!(!h.resting(&rt));
        // An empty account is not asked again and again.
        h.record_failure(&rt, &ProviderError::new(ErrorKind::Quota, "x"));
        assert!(h.resting(&rt));
        h.clear();
        assert!(!h.resting(&rt));
    }

    #[test]
    fn continuations_do_not_repeat() {
        let mut s = "Đây là một câu trả lời bị cắt giữa".to_string();
        join(&mut s, " chừng.");
        assert_eq!(s, "Đây là một câu trả lời bị cắt giữa chừng.");
        let mut s = "The quick brown fox jumps over".to_string();
        join(&mut s, "fox jumps over the lazy dog.");
        assert_eq!(s, "The quick brown fox jumps over the lazy dog.");
        // A short coincidence is not a repetition.
        let mut s = "a b".to_string();
        join(&mut s, "b c");
        assert_eq!(s, "a bb c");
    }

    // ---- against a scripted server

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Log = std::sync::Arc<Mutex<Vec<Value>>>;

    /// Answers request `i` with `script(i, body)`: a status and a body (an SSE body when 200).
    async fn server(script: impl Fn(usize, &Value) -> (u16, String) + Send + Sync + 'static) -> (String, Log) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let log: Log = Default::default();
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 16_384];
                let body = loop {
                    let n = s.read(&mut tmp).await.unwrap_or(0);
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let len: usize = head.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
                    if body.len() >= len || n == 0 {
                        break serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
                    }
                };
                let i = seen.lock().unwrap().len();
                seen.lock().unwrap().push(body.clone());
                let (status, text) = script(i, &body);
                let kind = if status == 200 { "text/event-stream" } else { "application/json" };
                let _ = s.write_all(format!("HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len()).as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        (format!("http://{addr}/v1"), log)
    }

    fn sse(chunks: &[Value]) -> (u16, String) {
        (200, chunks.iter().map(|c| format!("data: {c}\n\n")).collect::<String>() + "data: [DONE]\n\n")
    }

    fn says(text: &str, finish: &str) -> (u16, String) {
        sse(&[json!({"choices": [{"delta": {"content": text}}]}), json!({"choices": [{"delta": {}, "finish_reason": finish}]})])
    }

    fn calls(args: &str, finish: &str) -> (u16, String) {
        sse(&[json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "write_file", "arguments": args}}]}}]}), json!({"choices": [{"delta": {}, "finish_reason": finish}]})])
    }

    fn runtime(base: &str, model: &str) -> ResolvedModelRuntime {
        let mut c = Config::default();
        c.agents.defaults.provider = "box".into();
        c.agents.defaults.model = model.into();
        c.providers.insert("box".into(), crate::config::ProviderConfig { api_key: Some("k".into()), api_base: Some(base.into()), ..Default::default() });
        let mut rt = resolve_model_runtime(&c, None);
        rt.max_tokens = 1_000;
        rt
    }

    async fn run(chain: &[ResolvedModelRuntime]) -> Result<(LlmResponse, usize), ProviderError> {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_keep, cancel) = watch::channel(false);
        let tools = [json!({"type": "function", "function": {"name": "write_file", "parameters": {"type": "object"}}})];
        let msgs = [json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "x", "thinking_blocks": [1]}), json!({"role": "user", "content": "go"})];
        call_with_recovery(&reqwest::Client::new(), &ModelHealth::default(), chain, "auto", "s", &msgs, &tools, tx, cancel).await
    }

    #[tokio::test]
    async fn the_request_is_changed_until_it_fits_the_model() {
        let (base, log) = server(|_, b| {
            if b.get("temperature").is_some() {
                return (400, json!({"error": {"message": "Unsupported parameter: 'temperature' is not supported with this model.", "param": "temperature"}}).to_string());
            }
            if b["max_tokens"].as_u64() > Some(500) {
                return (400, json!({"error": {"message": "max_tokens is too large: 1000. This model supports at most 500 completion tokens"}}).to_string());
            }
            says("fine", "stop")
        })
        .await;
        let rt = runtime(&base, "picky");
        assert_eq!(run(&[rt.clone()]).await.unwrap().0.content, "fine");
        assert_eq!(log.lock().unwrap().len(), 3);
        // Learned: the next call is right at once.
        assert_eq!(run(&[rt]).await.unwrap().0.content, "fine");
        let log = log.lock().unwrap();
        assert!(log[3].get("temperature").is_none());
    }

    #[tokio::test]
    async fn a_model_without_tools_still_talks() {
        let (base, log) = server(|_, b| if b.get("tools").is_some() { (400, r#"{"error":{"message":"registry.ollama.ai/library/gemma:2b does not support tools"}}"#.into()) } else { says("hello", "stop") }).await;
        assert_eq!(run(&[runtime(&base, "gemma:2b")]).await.unwrap().0.content, "hello");
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_used_up_account_goes_to_the_next_model_at_once() {
        let (base, log) = server(|_, b| {
            if b["model"] == "poor" {
                (429, r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","code":"insufficient_quota"}}"#.into())
            } else {
                says("from backup", "stop")
            }
        })
        .await;
        let t = Instant::now();
        let (r, idx) = run(&[runtime(&base, "poor"), runtime(&base, "rich")]).await.unwrap();
        assert_eq!((r.content.as_str(), idx, log.lock().unwrap().len()), ("from backup", 1, 2));
        assert!(t.elapsed() < Duration::from_secs(2));
        // Alone: the error says what it is, after one request.
        let e = run(&[runtime(&base, "poor")]).await.unwrap_err();
        assert_eq!((e.kind, log.lock().unwrap().len()), (ErrorKind::Quota, 3));
    }

    #[tokio::test]
    async fn too_long_comes_back_with_the_limit_learned() {
        let (base, _) = server(|_, _| (400, r#"{"error":{"message":"This model's maximum context length is 9000 tokens. However, your messages resulted in 12000 tokens.","code":"context_length_exceeded"}}"#.into())).await;
        let mut rt = runtime(&base, "short");
        let e = run(&[rt.clone(), rt.clone()]).await.unwrap_err();
        assert_eq!((e.kind, e.at), (ErrorKind::Overflow, 0));
        model_limits::refresh(&mut rt);
        assert_eq!(rt.context_window_tokens, 9_000);
    }

    #[tokio::test]
    async fn a_cut_tool_call_gets_more_room() {
        let (base, log) = server(|i, _| if i == 0 { calls("{\"path\": \"a.txt\", \"content\": \"half of", "length") } else { calls("{\"path\": \"a.txt\", \"content\": \"all\"}", "tool_calls") }).await;
        let (r, _) = run(&[runtime(&base, "m")]).await.unwrap();
        assert_eq!(r.tool_calls[0].arguments, "{\"path\": \"a.txt\", \"content\": \"all\"}");
        let l = log.lock().unwrap();
        assert!(l.len() == 2 && l[1]["max_tokens"].as_u64() > l[0]["max_tokens"].as_u64());
        drop(l);
        // Always cut: the caller gets it marked, not an endless loop.
        let (base, log) = server(|_, _| calls("{\"path\": \"a", "length")).await;
        let (r, _) = run(&[runtime(&base, "m")]).await.unwrap();
        assert_eq!((r.finish_reason.as_str(), r.tool_calls.len()), ("length", 1));
        assert!(log.lock().unwrap().len() <= 3);
    }

    #[tokio::test]
    async fn empty_and_broken_replies() {
        // Empty twice, then an answer; the second try says what is missing.
        let (base, log) = server(|i, _| if i < 2 { sse(&[json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})]) } else { says("here", "stop") }).await;
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "here");
        let l = log.lock().unwrap();
        assert_eq!(l[2]["messages"].as_array().unwrap().last().unwrap()["content"], ANSWER_NOW);
        assert_eq!(l[1]["messages"], l[0]["messages"]);
        drop(l);
        // The connection ends in the middle of a sentence: it is continued.
        let (base, log) = server(|i, _| if i == 0 { (200, format!("data: {}\n\n", json!({"choices": [{"delta": {"content": "One two"}}]}))) } else { says(" three.", "stop") }).await;
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "One two three.");
        assert_eq!(log.lock().unwrap().len(), 2);
        // A server that never announces the end is believed from the second time on.
        let (base, log) = server(|_, _| (200, format!("data: {}\n\n", json!({"choices": [{"delta": {"content": "done"}}]})))).await;
        let rt = runtime(&base, "m");
        run(&[rt.clone()]).await.unwrap();
        let before = log.lock().unwrap().len();
        assert_eq!(run(&[rt]).await.unwrap().0.content, "done");
        assert_eq!(log.lock().unwrap().len(), before + 1);
    }

    #[tokio::test]
    async fn reasoning_the_provider_rejects_is_left_out() {
        let (base, log) = server(|i, _| if i == 0 { (400, r#"{"error":{"message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#.into()) } else { says("ok", "stop") }).await;
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "ok");
        assert_eq!(log.lock().unwrap().len(), 2);
    }
}
