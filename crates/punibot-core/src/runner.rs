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
//! sentence or of a tool call, or with a call that arrived as text and may only
//! be shown. Those are asked for again or continued. What they cost is booked
//! all the same ([`LlmResponse::spent`], [`ProviderError::spent`]).

use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};

use crate::config::{resolve_for_chat, Config, ResolvedModelRuntime};
use crate::context;
use crate::model_errors::Limit;
use crate::model_limits;
use crate::providers::{effort_levels, sends_effort_none, stream_chat, takes_reasoning_back, wire_effort, ErrorKind, LlmResponse, LlmUsage, ProviderError, StreamChunk, Unclear, NO_EFFORT_NONE, NO_EMPTY_REASONING, WANTS_REASONING};
use crate::sieve::{Offer, Sieve};

const MAX_PERSISTENT_IDENTICAL: u32 = 10;
const MAX_EMPTY_RETRIES: u32 = 2;
const MAX_LENGTH_CONTINUATIONS: u32 = 4;
/// How often in a row a call that arrived as broken markup is asked for again.
const MAX_LOST_CALLS: u32 = 2;
/// How often a model that is known to take tools is asked again with them.
const TOOL_REFUSALS: u32 = 2;
const FAILURES_BEFORE_REST: u32 = 3;
const REST: Duration = Duration::from_secs(60);
/// A key that is refused or a model that is gone stays so until the settings change,
/// which wakes them all ([`ModelHealth::clear`]).
const LONG_REST: Duration = Duration::from_secs(600);
/// A pause longer than this goes to the next model, if there is one.
const LONG_WAIT: Duration = Duration::from_secs(20);
/// And longer than this is not worth waiting for at all.
const LONGEST_WAIT: Duration = Duration::from_secs(300);

const CONTINUE_LENGTH: &str = "Your previous reply was cut off by the output limit. Continue exactly where it stopped, without repeating anything.";
const CONTINUE_CUT: &str = "The connection broke while you were answering. Continue exactly where your reply stopped, without repeating anything.";
const ANSWER_NOW: &str = "Your turn ended without a reply. Go on from here: take the next step, or write the answer now if the work is done. Do not repeat finished work.";
const STOPPED_REPEATING: &str = "Your previous reply got stuck repeating one passage and was stopped. Go back to the request: take the next step or write the answer, without that passage and without repeating finished work.";
const CALL_AGAIN: &str = "No tool ran: your last tool call arrived as broken text. Make the call again through the tool interface, as a real tool call, not as markup in your reply.";
const CALL_OR_TEXT: &str = "No tool ran: the reply above holds a tool call as plain text. If you meant it, make the call again through the tool interface and write nothing behind it. If you only wanted to show it, write the whole answer again with the markup in a code block.";
const WORDS_ONLY: &str = "No tool ran, and no more tools can be used now. Write the answer in plain words, without tool call markup.";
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
    pub(crate) fn resting(&self, rt: &ResolvedModelRuntime) -> bool {
        let map = self.inner.lock().unwrap();
        map.get(&model_key(rt)).and_then(|(_, until)| *until).is_some_and(|u| Instant::now() < u)
    }

    /// (A rest only counts where another model can stand in: [`call_for_turn`].)
    pub(crate) fn record_failure(&self, rt: &ResolvedModelRuntime, err: &ProviderError) {
        let mut map = self.inner.lock().unwrap();
        let entry = map.entry(model_key(rt)).or_insert((0, None));
        entry.0 += 1;
        let rest = match err.kind {
            // As long as the provider says; the chat stays with the other
            // model meanwhile, which also keeps that model's prompt cache.
            ErrorKind::RateLimited => Some(err.retry_after.unwrap_or(REST).clamp(Duration::from_secs(5), Duration::from_secs(3600))),
            ErrorKind::Quota => Some(err.retry_after.unwrap_or(LONG_REST).clamp(REST, Duration::from_secs(6 * 3600))),
            ErrorKind::Auth | ErrorKind::NoApiKey | ErrorKind::NoModel => Some(LONG_REST),
            // (Nothing answers at that address.)
            _ if err.status == Some(404) => Some(LONG_REST),
            // It has been asked several times already. Longer each time, so that a
            // server that is down does not hold up every step of a turn.
            ErrorKind::Server | ErrorKind::Network | ErrorKind::Timeout => Some((REST * (1 << (entry.0 - 1).min(4))).min(LONG_REST)),
            _ => (entry.0 >= FAILURES_BEFORE_REST).then_some(REST),
        };
        if let Some(d) = rest {
            entry.1 = Some(Instant::now() + d);
        }
    }

    pub(crate) fn record_success(&self, rt: &ResolvedModelRuntime) {
        self.inner.lock().unwrap().remove(&model_key(rt));
    }

    /// The settings changed (a new key, a top-up): every model gets a new chance.
    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

/// The models to try, in order: the chosen preset (of a combo all its models), then
/// `fallbackModels`, then any other preset named in `modelCallOrder`.
pub fn model_chain(cfg: &Config, preset: Option<&str>) -> Vec<ResolvedModelRuntime> {
    model_chain_for(cfg, preset, None)
}

/// [`model_chain`] for a chat that chose its own thinking level
/// ([`crate::effort`]; `None` is Auto): every model of the chain thinks at the
/// level nearest to it that it takes, and one that takes none as it would.
pub fn model_chain_for(cfg: &Config, preset: Option<&str>, effort: Option<&str>) -> Vec<ResolvedModelRuntime> {
    let defaults = &cfg.agents.defaults;
    let mut chain = vec![resolve_for_chat(cfg, preset, effort)];
    // (A combo among the others stands for its models as well.)
    let each = |name: &str| match crate::config::combo_models(cfg, name) {
        models if models.is_empty() => vec![name.to_string()],
        models => models,
    };
    let of = |combo: &str, name: &str| ResolvedModelRuntime { combo: combo.to_string(), ..resolve_for_chat(cfg, Some(name), effort) };
    let combo = chain[0].combo.clone();
    let mut candidates: Vec<ResolvedModelRuntime> = crate::config::combo_models(cfg, &combo).iter().map(|name| of(&combo, name)).collect();
    for fb in &defaults.fallback_models {
        if let Some(name) = fb.as_str() {
            if defaults.model_presets.contains_key(name) {
                candidates.extend(each(name).iter().map(|name| of("", name)));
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
            candidates.extend(each(name).iter().map(|name| of("", name)));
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
        _ if err.lost_calls => say!("The tool calls arrive as broken text", "Lệnh gọi công cụ đến ở dạng chữ hỏng"),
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

/// Whether the user hears again what a model goes without ([`say_what_is_left_out`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Begins {
    /// It is the turn's first request.
    Turn,
    /// He has sent a file in the middle of the turn: if it is a picture, only that.
    File,
    Nothing,
}

/// What every attempt needs.
struct Call<'a> {
    http: &'a reqwest::Client,
    persistent: bool,
    /// Another model is there when this one fails.
    others: bool,
    system_prompt: &'a str,
    /// The conversation as the caller sent it, without what an attempt adds.
    messages: &'a [Value],
    tools: &'a [Value],
    /// Tools the turn holds back: a call that came as text may name them.
    held: &'a [Value],
    /// `[wait]` or `[bye]` alone is a reply ([`call_for_turn`]).
    signs: bool,
    begins: Begins,
    chunk_tx: &'a mpsc::UnboundedSender<StreamChunk>,
}

impl Call<'_> {
    fn notice(&self, text: String) {
        let _ = self.chunk_tx.send(StreamChunk::Notice(text));
    }

    /// What was streamed is thrown away: the reply comes again.
    fn reset(&self) {
        self.reset_behind("");
    }

    /// The same for the rest of an answer: what stood there before it stays.
    /// That is sent in any case, if only as an empty text: a thought right behind
    /// a reset means something else, that what stood there was one (`Sieve`).
    fn reset_behind(&self, so_far: &str) {
        let _ = self.chunk_tx.send(StreamChunk::Reset);
        let _ = self.chunk_tx.send(StreamChunk::TextDelta(so_far.to_string()));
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

/// What the user hears when a request goes out without its tools or pictures.
fn left_out(rt: &ResolvedModelRuntime, field: &str) -> String {
    match field {
        "tools" => say!("{} takes no tools: it can only talk here", "{} không dùng được công cụ: ở đây nó chỉ trò chuyện được", model_label(rt)),
        _ => say!("{} does not see pictures: they were left out", "{} không xem được ảnh: đã bỏ ảnh khỏi yêu cầu", model_label(rt)),
    }
}

/// What was refused in another turn is said again at the start of a new one:
/// "it only talks" looks like a fault otherwise. That of a picture is said when it
/// comes, in the middle of one as well. (The messages do not tell where a turn
/// begins: the one before may have ended with the result of a tool.)
fn say_what_is_left_out(call: &Call, rt: &ResolvedModelRuntime, messages: &[Value]) {
    if call.begins == Begins::Nothing || rt.background {
        return;
    }
    let refused = model_limits::refused(rt);
    // What has come since the last reply: notes may stand behind the picture.
    let new = messages.iter().rev().take_while(|m| m["role"] == "user");
    let picture = new.filter_map(|m| m["content"].as_array()).flatten().any(|b| b["type"] == "image_url");
    for (field, sent) in [("tools", call.begins == Begins::Turn && !call.tools.is_empty()), ("images", picture)] {
        if sent && refused.contains(field) {
            call.notice(left_out(rt, field));
        }
    }
}

/// How much output a server allows, when it did not say it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Guess {
    /// The refusal was about the output.
    Output,
    /// It gave no reason, or one that passes.
    Blind,
}

/// Asks for less output when that is what is wrong, or may be. `None`: it is
/// not. With a [`Guess`] nobody said how much is allowed: what then works is
/// worth remembering. `blind`: less was tried before without a reason; `again`:
/// the server says the same for the second time.
fn ask_for_less(call: &Call, rt: &mut ResolvedModelRuntime, messages: &[Value], err: &ProviderError, blind: bool, again: bool) -> Option<Option<Guess>> {
    /// What most servers allow.
    const USUAL: [u32; 7] = [64_000, 32_000, 16_000, 8_000, 4_000, 2_000, 1_000];
    let now = if rt.max_tokens == 0 { u32::MAX } else { rt.max_tokens };
    let blind_may_help = || rt.output_auto && !wire_effort(rt).is_some_and(|sent| err.refused_level(&sent).is_some());
    let fits = |n: u64| (256..now as u64).contains(&n).then_some(n as u32);
    let (next, guess) = match err.kind {
        ErrorKind::OutputCap => {
            // So that the next request fits at once.
            if let Some(n) = err.named_window().filter(|_| matches!(err.limit, Some(Limit::Room(_)))) {
                model_limits::learn_window(rt, n);
            }
            let named = match err.limit {
                Some(Limit::Output(n)) => fits(n).inspect(|n| model_limits::learn_output(rt, *n as u64)),
                Some(Limit::Room(n)) => fits(n.saturating_sub(64)),
                _ => None,
            };
            let guess = if matches!(err.limit, Some(Limit::Room(_))) { Guess::Blind } else { Guess::Output };
            match named {
                Some(n) => (n, None),
                None => (USUAL.into_iter().find(|n| *n < now)?, Some(guess)),
            }
        }
        // The window (or the tokens of a minute) holds the conversation, only
        // not so much output next to it.
        ErrorKind::Overflow => {
            let Some(Limit::Window(n)) = err.limit else { return None };
            let input = request_size(call, rt, messages);
            let room = fits(n.checked_sub(input + input / 4 + 256)?).filter(|r| *r >= 1_024)?;
            model_limits::learn_window(rt, n);
            (room, None)
        }
        // A relay takes the price of the whole output from the balance first.
        ErrorKind::Quota if err.charges_ahead() && rt.max_tokens > 0 => (USUAL.into_iter().find(|n| *n < now && *n >= 4_000)?, Some(Guess::Blind)),
        // Relays hide why their server refuses. More output than is usual, asked
        // for by nobody but us, is the first thing to go without.
        ErrorKind::BadRequest if err.gives_no_reason() && rt.max_tokens > if blind { USUAL[3] } else { USUAL[0] } && blind_may_help() => (if blind { USUAL[3] } else { USUAL[0] }, Some(Guess::Blind)),
        // Some of them answer 500 to everything.
        ErrorKind::Server if again && err.status == Some(500) && rt.max_tokens > USUAL[0] && blind_may_help() => (USUAL[0], Some(Guess::Blind)),
        _ => return None,
    };
    rt.max_tokens = next;
    Some(guess)
}

/// Tokens of a request with these messages, about.
fn request_size(call: &Call, rt: &ResolvedModelRuntime, messages: &[Value]) -> u64 {
    let fixed = context::estimate_tokens(call.system_prompt) + call.tools.iter().map(|t| context::estimate_tokens(&t.to_string())).sum::<usize>();
    context::Meter::new(rt).size(fixed, messages) as u64
}

/// Request fields that hold the thinking level.
const LEVEL_FIELDS: [&str; 3] = ["reasoning_effort", "reasoning", "output_config"];

/// The server does not take the thinking level that was sent: the nearest one
/// it names (`named`), else the preset's, else the nearest other one. Kept for
/// this level only and for an hour, since a relay may ask another server the
/// next time. The user hears it once.
fn other_level(call: &Call, rt: &mut ResolvedModelRuntime, sent: &str, named: &[&'static str]) -> bool {
    let level = rt.reasoning_effort.clone().unwrap_or_default();
    let refused = model_limits::refused(rt);
    // Thinking is not switched off for it.
    let free = |l: &&'static str| *l != "none" && *l != sent && !refused.contains(&format!("effort:{l}"));
    let own = rt.preset_effort.as_deref().and_then(|e| crate::effort::normalize(e).ok().flatten()).filter(|l| free(l));
    let choice: Vec<&'static str> = named.iter().copied().filter(|l| free(l)).collect();
    let next = if !choice.is_empty() {
        crate::effort::fit(&level, &choice)
    } else if rt.chat_effort && own.is_some() {
        own
    } else {
        crate::effort::fit(&level, &effort_levels(rt).into_iter().filter(|l| free(l)).collect::<Vec<_>>())
    };
    model_limits::learn_level(rt, sent, next);
    rt.reasoning_effort = next.map(str::to_string);
    rt.chat_effort = false;
    call.notice(match next {
        Some(next) => say!("{} does not take the thinking level \"{sent}\": it thinks at \"{next}\" for now", "{} không nhận mức suy luận \"{sent}\": tạm dùng mức \"{next}\"", model_label(rt)),
        None => say!("{} does not take the thinking level \"{sent}\": it thinks at its own setting", "{} không nhận mức suy luận \"{sent}\": dùng mức của model", model_label(rt)),
    });
    true
}

/// What a request went out with. What is known when its answer comes may be
/// more than that: another request to the same server has learned it meanwhile.
struct Sent {
    /// Fields that were left out.
    without: BTreeSet<String>,
    /// The reasoning of earlier replies was in it.
    reasoning: bool,
    /// So was the thinking level "none".
    none: bool,
}

impl Sent {
    fn of(rt: &ResolvedModelRuntime) -> Self {
        Sent { without: model_limits::refused(rt), reasoning: takes_reasoning_back(rt), none: sends_effort_none(rt) }
    }

    /// The server refuses this field. False when it was not in the request: then
    /// it is no use to send it again without.
    fn refused(&self, rt: &ResolvedModelRuntime, field: &str) -> bool {
        model_limits::learn_refused(rt, field);
        !self.without.contains(field)
    }
}

/// Changes the request after an error that says what is wrong with it.
/// Returns false when there is nothing to change.
fn repair(call: &Call, rt: &mut ResolvedModelRuntime, messages: &mut Vec<Value>, err: &ProviderError, sent: &Sent) -> bool {
    match err.kind {
        ErrorKind::BadRequest | ErrorKind::Other | ErrorKind::Server if err.wants_reasoning() => {
            // The request is built with an empty one wherever it is missing.
            model_limits::forget_refused(rt, "reasoning_content");
            model_limits::learn_refused(rt, WANTS_REASONING);
            if !sent.reasoning {
                return takes_reasoning_back(rt);
            }
            // It was there, only empty where a reply had none: a strict server
            // takes that for missing.
            rt.api == "chat_completions" && sent.refused(rt, NO_EMPTY_REASONING)
        }
        ErrorKind::BadRequest | ErrorKind::Other | ErrorKind::Server if err.replay_rejected() => drop_replay(messages),
        ErrorKind::BadRequest => {
            let field = err.refused_field();
            // Only the word "none", which a call behind the scenes sends: the
            // field stays for the chat's level.
            if (field == Some("reasoning_effort") || err.gives_no_reason()) && sent.none {
                return sent.refused(rt, NO_EFFORT_NONE);
            }
            if field.is_none_or(|f| LEVEL_FIELDS.contains(&f)) {
                if let Some((sent, named)) = wire_effort(rt).and_then(|sent| err.refused_level(&sent).map(|n| (sent, n))) {
                    return other_level(call, rt, &sent, &named);
                }
            }
            let Some(field) = field else { return false };
            // A switch that goes with the chat's own level: back to the preset's.
            if rt.chat_effort && matches!(field, "output_config" | "thinking" | "thinking.enabled" | "thinking.disabled" | "enable_thinking" | "reasoning_split") {
                return other_level(call, rt, &rt.reasoning_effort.clone().unwrap_or_default(), &[]);
            }
            if !sent.refused(rt, field) {
                return false;
            }
            match field {
                "tools" | "images" => call.notice(left_out(rt, field)),
                "reasoning_effort" | "reasoning" if rt.reasoning_effort.is_some() && !rt.background => {
                    call.notice(say!("{} knows no thinking levels: it thinks at its own setting", "{} không có mức suy luận để chọn: dùng mức của model", model_label(rt)));
                }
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

/// Everything the model has read for this call: its instructions, the messages,
/// what tools returned, and what it wrote into calls of its own. A call that
/// stands in there as text is quoted when it comes back. Half an answer or a
/// nudge an attempt adds does not count.
fn has_read(call: &Call) -> String {
    let mut out = call.system_prompt.to_string();
    for m in call.messages {
        if m["role"] != "assistant" {
            out.push('\n');
            out.push_str(&just_read(std::slice::from_ref(m)));
        }
        for c in m["tool_calls"].as_array().into_iter().flatten() {
            out.push('\n');
            out.push_str(c.pointer("/function/arguments").and_then(Value::as_str).unwrap_or(""));
        }
    }
    out
}

/// One model until it answers, with pauses between the attempts. `so_far`: the
/// answer up to here, when the rest of it is asked for; the reply then holds
/// the whole.
async fn call_one(call: &Call<'_>, rt: &mut ResolvedModelRuntime, messages: &[Value], so_far: &str, cancel_rx: &mut watch::Receiver<bool>) -> Result<LlmResponse, ProviderError> {
    let mut messages = std::borrow::Cow::Borrowed(messages);
    let (mut attempt, mut identical, mut repairs, mut tool_refusals) = (0u32, 0u32, 0u32, 0u32);
    let mut last_msg = String::new();
    // Less output than was asked for at first, and why it is thought to help.
    let mut less: Option<(u32, Guess)> = None;
    let read = || has_read(call);
    let by_interface = model_limits::surely_takes_tools(&crate::bedrock::known_as(rt));
    loop {
        let (tx, rx) = mpsc::unbounded_channel::<StreamChunk>();
        let stuck = Arc::new(Notify::new());
        let sieve = Sieve::new(call.chunk_tx.clone(), stuck.clone());
        let sieve = tokio::spawn(if so_far.is_empty() { sieve } else { sieve.behind(so_far) }.run(rx));
        let sent = Sent::of(rt);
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
        let whole = |more: &str| {
            let mut all = so_far.to_string();
            join(&mut all, more);
            all
        };
        let mut err = match res {
            Ok(mut r) => {
                look_at_the_end(rt, &mut r);
                if r.usage.is_empty() && !r.spent.is_empty() {
                    // Broken off by us (`CallParts::stuck`): its request was read all the same.
                    r.spent.prompt_tokens = request_size(call, rt, &messages) as i64;
                }
                // The bridge to Gemini's web app has its own form of calls.
                if rt.backend == "gemini_web" {
                    r.content = whole(&r.content);
                } else {
                    sieve.settle(&mut r, &Offer { tools: call.tools, held: call.held, by_interface, words_only: rt.no_tool_calls, so_far, read: &read });
                }
                if !r.tool_calls.is_empty() {
                    model_limits::forget_refused(rt, "tools");
                }
                match less {
                    Some((_, Guess::Output)) => model_limits::learn_output(rt, rt.max_tokens as u64),
                    Some((_, Guess::Blind)) => model_limits::guess_output(rt, rt.max_tokens),
                    None => {}
                }
                return Ok(r);
            }
            Err(e) if e.kind == ErrorKind::Cancelled && !*cancel_rx.borrow() => match sieve.stuck_reply(&Offer { tools: call.tools, held: call.held, by_interface, words_only: rt.no_tool_calls, so_far, read: &read }) {
                Some(mut r) => {
                    r.spent.prompt_tokens = request_size(call, rt, &messages) as i64;
                    r.content = whole(&r.content);
                    return Ok(r);
                }
                None => e,
            },
            Err(e) => e,
        };
        if err.kind == ErrorKind::Cancelled || *cancel_rx.borrow() {
            return Err(ProviderError::cancelled());
        }
        // A relay asks several servers for the same model, and one of them is set
        // up without tools. Only when it goes on like that, and no other model
        // is there, the model has to do without them.
        if err.kind == ErrorKind::BadRequest && err.refused_field() == Some("tools") && model_limits::surely_takes_tools(&crate::bedrock::known_as(rt)) && (call.others || tool_refusals < TOOL_REFUSALS) {
            tool_refusals += 1;
            err.kind = ErrorKind::Server;
        }
        let asked = less.map_or(rt.max_tokens, |(n, _)| n);
        let again = identical == 1 && err.message == last_msg;
        let lowered = if repairs < 8 { ask_for_less(call, rt, &messages, &err, matches!(less, Some((_, Guess::Blind))), again) } else { None };
        if let Some(guess) = lowered {
            less = guess.map(|g| (asked, g));
        }
        if lowered.is_some() || (repairs < 8 && repair(call, rt, messages.to_mut(), &err, &sent)) {
            repairs += 1;
            if streamed {
                call.reset_behind(so_far);
            }
            continue;
        }
        // It was not that.
        if let Some((n, _)) = less.take() {
            rt.max_tokens = n;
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
            call.reset_behind(so_far);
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
    total.spent.add(&r.spent);
}

/// Appends a continuation without the words it repeats from the end of `text`.
pub(crate) fn join(text: &mut String, more: &str) {
    let tail_from = text.char_indices().rev().nth(400).map_or(0, |(i, _)| i);
    let tail = &text[tail_from..];
    let repeated = tail
        .char_indices()
        .map(|(i, _)| &tail[i..])
        .find(|s| s.chars().count() >= 12 && more.starts_with(s))
        .map_or(0, str::len);
    text.push_str(&more[repeated..]);
}

/// Servers that never say that a reply is complete, each with its model: a relay
/// asks another server for another model.
static NO_END: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn end_key(rt: &ResolvedModelRuntime) -> String {
    format!("{}@{}", rt.model, rt.api_base)
}

fn never_ends(rt: &ResolvedModelRuntime) -> bool {
    NO_END.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|s| s.contains(&end_key(rt)))
}

/// Whether a reply that came without a word why it ended is whole. That depends
/// on the server: one that has given a reason before broke off in the middle,
/// one that never gives any is believed.
fn look_at_the_end(rt: &ResolvedModelRuntime, r: &mut LlmResponse) {
    // (Some give a reason only with a tool call: that says nothing about words.)
    if matches!(r.finish_reason.as_str(), "stop" | "length") {
        model_limits::learn_says_why(rt, true);
        if let Some(s) = NO_END.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            s.remove(&end_key(rt));
        }
    } else if r.no_reason && model_limits::says_why(rt) {
        r.cut = true;
    } else if r.cut && !r.broken && never_ends(rt) {
        r.cut = false;
    }
}

/// The last call of a reply that was cut off has all it needs. One without any
/// arguments was cut off right behind its name, unless its tool takes none: with
/// what the tool does by default it could do more than was meant.
fn calls_complete(call: &Call, r: &LlmResponse) -> bool {
    let takes_none = |name: &str| {
        let known = [call.tools, call.held].into_iter().find_map(|defs| {
            let real = crate::tools::repair::resolve_name(defs, name)?;
            defs.iter().find(|d| d.pointer("/function/name").and_then(Value::as_str) == Some(real))
        });
        known.and_then(|d| d.pointer("/function/parameters/properties")).and_then(Value::as_object).is_some_and(|p| p.is_empty())
    };
    r.tool_calls.last().is_none_or(|c| if c.arguments.trim().is_empty() { takes_none(&c.name) } else { serde_json::from_str::<Value>(&c.arguments).is_ok() })
}

/// A level this model refused within the last hour (`other_level` learned it):
/// what was found instead, from the start. A turn resolves its models once, and
/// `repair` changes only the copy of one call, so without this every later call
/// would be refused, repaired and told about again.
fn drop_refused_effort(rt: &mut ResolvedModelRuntime) {
    // What was found instead may have been refused later.
    for _ in 0..crate::effort::LEVELS.len() {
        let Some(level) = rt.reasoning_effort.clone() else { return };
        let Some(found) = model_limits::instead_of_level(rt, &level) else { return };
        let refused = model_limits::refused(rt);
        let free = |l: &&'static str| *l != "none" && *l != level && !refused.contains(&format!("effort:{l}"));
        let own = rt.preset_effort.as_deref().filter(|_| rt.chat_effort).and_then(|e| crate::effort::normalize(e).ok().flatten()).filter(|l| free(l));
        let near = || crate::effort::fit(&level, &effort_levels(rt).into_iter().filter(|l| free(l)).collect::<Vec<_>>());
        let next = found.or_else(|| own.or_else(near).map(str::to_string));
        rt.reasoning_effort = next;
        rt.chat_effort = false;
    }
}

/// The thinking of a reply that has no words, as a message for the next try.
/// `None` for models that do not take it back.
fn thinking_of(rt: &ResolvedModelRuntime, r: &LlmResponse) -> Option<Value> {
    (!r.reasoning.trim().is_empty() && takes_reasoning_back(rt)).then(|| json!({ "role": "assistant", "content": "", "reasoning_content": r.reasoning }))
}

/// The same for a reply the next try has to speak of: with its words.
fn words_of(rt: &ResolvedModelRuntime, r: &LlmResponse, text: &str) -> Value {
    let mut m = thinking_of(rt, r).unwrap_or_else(|| json!({ "role": "assistant" }));
    m["content"] = json!(text);
    m
}

/// One model until there is a reply worth having (`reply_worth_having`). What
/// the replies cost that were given up comes along, also with an error.
async fn call_model(call: &Call<'_>, rt: &ResolvedModelRuntime, cancel_rx: &mut watch::Receiver<bool>) -> Result<LlmResponse, ProviderError> {
    let mut spent = LlmUsage::default();
    let mut res = reply_worth_having(call, rt, &mut spent, cancel_rx).await;
    match &mut res {
        Ok(r) => r.spent.add(&spent),
        Err(e) => e.spent.add(&spent),
    }
    res
}

/// Asks again for empty replies, with more room for cut tool calls, and for
/// calls that came as text; puts cut texts together.
async fn reply_worth_having(call: &Call<'_>, rt: &ResolvedModelRuntime, spent: &mut LlmUsage, cancel_rx: &mut watch::Receiver<bool>) -> Result<LlmResponse, ProviderError> {
    let messages = call.messages;
    let mut rt = rt.clone();
    drop_refused_effort(&mut rt);
    let (mut empties, mut broken, mut loops, mut lost) = (0u32, 0u32, 0u32, 0u32);
    // Asked whether a call was meant or shown.
    let mut asked = false;
    // For this call only: never stored, gone with the next request. The thinking
    // of the attempt before goes along where the model takes it back: it has
    // been paid for, and the nudge speaks of it.
    let mut nudge: Option<&str> = None;
    let mut thought: Option<Value> = None;
    let given_up = |spent: &mut LlmUsage, r: &LlmResponse| {
        spent.add(&r.usage);
        spent.add(&r.spent);
    };
    say_what_is_left_out(call, &rt, messages);
    let mut resp = loop {
        let with_nudge;
        let msgs: &[Value] = match nudge {
            Some(text) => {
                with_nudge = messages.iter().cloned().chain(thought.clone()).chain([json!({ "role": "user", "content": text })]).collect::<Vec<_>>();
                &with_nudge
            }
            None => messages,
        };
        let mut r = match call_one(call, &mut rt, msgs, "", cancel_rx).await {
            Ok(r) => r,
            // A reply without words may be what this server does not take.
            Err(e) if e.kind == ErrorKind::BadRequest && thought.take().is_some() => continue,
            Err(e) => return Err(e),
        };
        if r.finish_reason == "refusal" && r.content.trim().is_empty() && r.tool_calls.is_empty() {
            given_up(spent, &r);
            return Err(ProviderError::new(ErrorKind::Refused, say!("The model declined without an answer.", "Model từ chối và không trả lời.")));
        }
        if r.finish_reason == "loop" || (r.finish_reason == "length" && crate::stream_text::repeats_itself(&r.content)) {
            loops += 1;
            if loops == 1 {
                (nudge, thought) = (Some(STOPPED_REPEATING), None);
                given_up(spent, &r);
                call.reset();
                call.notice(say!("The model got stuck repeating itself — asking again", "Model bị lặp đi lặp lại một đoạn — đang hỏi lại"));
                continue;
            }
            call.notice(say!("The model keeps repeating itself; its reply was cut short", "Model vẫn lặp lại một đoạn; câu trả lời bị dừng ở đó"));
            r.finish_reason = "stop".into();
            break r;
        }
        let limit = r.finish_reason == "length";
        // Words were asked for, and only a call came. Once more, then the
        // caller says what there is to say.
        if rt.no_tool_calls && (r.leaked || !r.tool_calls.is_empty()) && r.content.trim().is_empty() {
            lost += 1;
            if lost == 1 {
                nudge = Some(WORDS_ONLY);
                thought = thinking_of(&rt, &r);
                given_up(spent, &r);
                call.reset();
                continue;
            }
            (r.leaked, r.finish_reason) = (false, "stop".into());
            break r;
        }
        // The reply says that it calls a tool, and there is none: the server's
        // parser lost it.
        let vanished = r.finish_reason == "tool_calls" && r.tool_calls.is_empty() && !call.tools.is_empty();
        if (r.leaked || vanished) && !rt.no_tool_calls {
            lost += 1;
            if lost <= MAX_LOST_CALLS && !(asked && r.unclear.is_some()) {
                if let Some(n) = model_limits::larger_output(&rt).filter(|_| limit && !rt.background) {
                    rt.max_tokens = n;
                }
                given_up(spent, &r);
                call.reset();
                match &r.unclear {
                    // It may be an answer about calls, or one that was meant.
                    Some(u) => {
                        asked = true;
                        (nudge, thought) = (Some(CALL_OR_TEXT), Some(words_of(&rt, &r, &u.text)));
                        call.notice(say!("The reply holds a tool call as plain text — asking whether it was meant", "Câu trả lời có lệnh gọi công cụ viết dạng chữ — đang hỏi lại xem có phải lệnh thật không"));
                    }
                    None => {
                        (nudge, thought) = (Some(CALL_AGAIN), thinking_of(&rt, &r));
                        call.notice(say!("The model's tool call arrived as broken text — asking again", "Lệnh gọi công cụ của model đến ở dạng chữ hỏng — đang hỏi lại"));
                    }
                }
                continue;
            }
            if let Some(u) = r.unclear.take() {
                take_as_text(call, &mut r, u);
                break r;
            }
            if r.leaked || r.content.trim().is_empty() {
                given_up(spent, &r);
                return Err(ProviderError::lost_calls(lost));
            }
            r.finish_reason = "stop".into();
        }
        // What is left are the words beside the markup.
        r.leaked = false;
        if !r.tool_calls.is_empty() {
            if !(limit || r.cut) {
                break r;
            }
            if calls_complete(call, &r) {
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
                given_up(spent, &r);
                call.reset();
                call.notice(say!("The model's step was cut off before it was complete — asking again", "Bước làm của model bị cắt giữa chừng — đang hỏi lại"));
                // More room helps at once; a server that broke off gets a moment.
                if r.cut && !sleep_or_cancel(pause(broken), cancel_rx).await {
                    return Err(ProviderError::cancelled());
                }
                continue;
            }
            break r;
        }
        // (A mood alone is a face without words, and a sign nobody asked for is none.)
        if crate::mood::says_something(&r.content, call.signs) {
            break r;
        }
        if rt.may_be_silent && !limit && !r.cut {
            break r;
        }
        // Not a word, not a thought, and nothing on the bill, or it broke off
        // while the model still thought: the server has trouble, not the model.
        // It gets a moment, as after any other error.
        let outage = r.cut || (!limit && r.content.trim().is_empty() && r.reasoning.trim().is_empty() && r.usage.completion_tokens == 0);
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
            // (Half a thought is no silence, whatever was said before.)
            if r.cut || (outage && !rt.may_be_silent) {
                given_up(spent, &r);
                let n = empties + 1;
                return Err(ProviderError::new(
                    ErrorKind::Server,
                    if r.cut { say!("The reply broke off {n} times in a row.", "Câu trả lời bị ngắt giữa chừng {n} lần liên tiếp.") } else { say!("The server sent {n} empty replies in a row.", "Máy chủ trả về {n} câu trả lời rỗng liên tiếp.") },
                ));
            }
            break r;
        }
        empties += 1;
        given_up(spent, &r);
        // The first time as it is, then with a word about it. (Not when it was
        // broken off: the model has forgotten nothing, and half a thought is none.)
        let has_thought = !r.reasoning.trim().is_empty();
        if !r.cut && (empties > 1 || (has_thought && !limit)) {
            nudge = Some(if has_thought { ANSWER_AFTER_THINKING } else { ANSWER_NOW });
            thought = thinking_of(&rt, &r);
        }
        // (A tag may stand there as well, or half of one: the next words would go
        // on behind it.)
        if has_thought || !r.content.trim().is_empty() || (r.cut && !r.content.is_empty()) {
            call.reset();
        }
        call.notice(if r.cut { say!("The reply broke off before its first word — asking again", "Câu trả lời bị ngắt khi chưa có chữ nào — đang hỏi lại") } else { say!("The model returned an empty reply — asking again", "Model trả lời rỗng — đang hỏi lại") });
        if outage && !sleep_or_cancel(pause(empties), cancel_rx).await {
            return Err(ProviderError::cancelled());
        }
    };

    let mut more = 0;
    // The rest came as a call nobody could read.
    let mut again = false;
    // One of the replies with the rest brought nothing: trouble, and no habit.
    let mut trouble = false;
    let continuations = if rt.background { 1 } else { MAX_LENGTH_CONTINUATIONS };
    while (resp.finish_reason == "length" || resp.cut) && resp.tool_calls.is_empty() && !resp.content.trim().is_empty() && more < continuations {
        more += 1;
        let (was_cut, was_broken) = (resp.cut, resp.broken);
        let mut msgs = messages.to_vec();
        let mut said = json!({ "role": "assistant", "content": resp.content });
        if !resp.reasoning.is_empty() && takes_reasoning_back(&rt) {
            said["reasoning_content"] = json!(resp.reasoning);
        }
        msgs.push(said);
        msgs.push(json!({ "role": "user", "content": if again { CALL_AGAIN } else if was_cut { CONTINUE_CUT } else { CONTINUE_LENGTH } }));
        // Read together with what stands before it: a code block that was open
        // there is still open.
        let mut next = match call_one(call, &mut rt, &msgs, &resp.content, cancel_rx).await {
            Ok(n) => n,
            Err(e) if e.kind == ErrorKind::Cancelled => {
                given_up(spent, &resp);
                return Err(e);
            }
            // What is there already is better than an error: the caller gets both.
            Err(e) => {
                resp.spent.add(&e.spent);
                resp.broke_off = Some(e);
                break;
            }
        };
        add_usage(&mut resp, &next);
        if let Some(u) = next.unclear.take() {
            take_as_text(call, &mut next, u);
        }
        let nothing_new = next.content.trim_end().len() <= resp.content.trim_end().len();
        // (Counted and without a thought, it is a model that has nothing to add.)
        trouble |= nothing_new && (next.usage.completion_tokens == 0 || !next.reasoning.trim().is_empty());
        resp.content = next.content;
        resp.reasoning.push_str(&next.reasoning);
        again = next.leaked && !rt.no_tool_calls;
        if again {
            lost += 1;
            if lost > MAX_LOST_CALLS || more == continuations {
                given_up(spent, &resp);
                return Err(ProviderError::lost_calls(lost));
            }
            resp.cut = true;
            continue;
        }
        resp.tool_calls = next.tool_calls;
        resp.finish_reason = next.finish_reason;
        resp.replay = next.replay;
        resp.cut = next.cut;
        resp.broken = next.broken;
        if was_cut && next.cut && !was_broken && !next.broken && !model_limits::says_why(&rt) {
            // Twice in a row: this server just does not say when it is done.
            NO_END.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).insert(end_key(&rt));
            resp.cut = false;
        }
        // It has trouble: asked again at once it would send the same nothing.
        if resp.cut && nothing_new && more < continuations && !sleep_or_cancel(pause(more - 1), cancel_rx).await {
            given_up(spent, &resp);
            return Err(ProviderError::cancelled());
        }
    }
    // What there is stands, and the user hears that it is not all.
    if resp.broke_off.is_none() && resp.tool_calls.is_empty() && !resp.content.trim().is_empty() {
        resp.broke_off = if resp.cut {
            if more == MAX_LENGTH_CONTINUATIONS && !resp.broken && !trouble {
                // As often as that, and with words every time, it is no trouble:
                // this server has stopped saying why its replies end.
                model_limits::learn_says_why(&rt, false);
            }
            Some(ProviderError::new(ErrorKind::Server, say!("The reply broke off {} times in a row.", "Câu trả lời bị ngắt giữa chừng {} lần liên tiếp.", more + 1)))
        } else if resp.finish_reason == "length" {
            Some(ProviderError::endless(&rt.model, more))
        } else if resp.finish_reason == "refusal" {
            Some(ProviderError::new(ErrorKind::Refused, say!("The model's safety filter ended the answer here.", "Bộ lọc an toàn của model đã ngắt câu trả lời ở đây.")))
        } else {
            None
        };
    }
    // Half a call gets an error for an answer. One without a letter of its
    // arguments is left open for that: else it would be run without any.
    if (resp.cut || resp.finish_reason == "length") && !calls_complete(call, &resp) {
        if let Some(c) = resp.tool_calls.last_mut().filter(|c| c.arguments.trim().is_empty()) {
            c.arguments = "{".into();
        }
    }
    (resp.cut, resp.broken) = (false, false);
    Ok(resp)
}

/// A reply with a call that may only be shown is an answer after all: nothing
/// of it was run, and the user hears that.
fn take_as_text(call: &Call, r: &mut LlmResponse, u: Unclear) {
    let _ = call.chunk_tx.send(StreamChunk::TextDelta(u.rest));
    r.content = u.text;
    r.leaked = false;
    // One the limit cut off goes on.
    if r.finish_reason != "length" {
        r.finish_reason = "stop".into();
    }
    call.notice(say!("The tool call in this answer is only text: nothing was run", "Lệnh gọi công cụ trong câu trả lời này chỉ là chữ: PUNI không chạy gì"));
}

/// Calls the first healthy model in `chain`, falling back to the next one on
/// failure. Returns the response and the index in `chain` of the model used.
/// A conversation that is too long for a model comes back as `Overflow`, with
/// the index in `ProviderError::at`: the caller has to shorten it. `held`: tools
/// the caller can run although the request does not list them.
#[allow(clippy::too_many_arguments)]
pub async fn call_with_recovery(
    http: &reqwest::Client,
    health: &ModelHealth,
    chain: &[ResolvedModelRuntime],
    retry_mode: &str,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    held: &[Value],
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(LlmResponse, usize), ProviderError> {
    call_for_turn(http, health, chain, retry_mode, system_prompt, messages, tools, held, false, Begins::Nothing, chunk_tx, cancel_rx).await
}

/// Which model of the chain a conversation is fitted to: the first one, and in a combo
/// the first with room for real work. One that reads little is asked while the chat is
/// short; it is no reason to cut the chat, the prompt and the tools for all the others.
pub fn lead(chain: &[ResolvedModelRuntime]) -> usize {
    const ROOMY: u32 = 48_000;
    if chain.len() < 2 || chain[0].combo.is_empty() {
        return 0;
    }
    let of_combo = chain.iter().take_while(|rt| rt.combo == chain[0].combo).count();
    // (Of several with the same window the first.)
    let largest = (0..of_combo).rev().max_by_key(|i| chain[*i].context_window_tokens).unwrap_or(0);
    (0..of_combo).find(|i| chain[*i].context_window_tokens >= ROOMY).unwrap_or(largest)
}

/// What a reply has cost that is given up.
fn all_of(r: LlmResponse) -> LlmUsage {
    let mut all = r.usage;
    all.add(&r.spent);
    all
}

/// [`call_with_recovery`] for a turn. In a combo (`chain[0].combo`) whatever goes wrong
/// with one model is a reason to ask the next. `signs`: the user has spoken, and `[wait]` or
/// `[bye]` alone is a whole reply to that. Else it is an empty one, and the model
/// is asked again as after any other. `begins`: see [`Begins`].
#[allow(clippy::too_many_arguments)]
pub async fn call_for_turn(
    http: &reqwest::Client,
    health: &ModelHealth,
    chain: &[ResolvedModelRuntime],
    retry_mode: &str,
    system_prompt: &str,
    messages: &[Value],
    tools: &[Value],
    held: &[Value],
    signs: bool,
    begins: Begins,
    chunk_tx: mpsc::UnboundedSender<StreamChunk>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(LlmResponse, usize), ProviderError> {
    let mut last_err: Option<ProviderError> = None;
    // Used up by models that did not make it.
    let mut others: Vec<(usize, LlmUsage)> = Vec::new();
    let in_combo = chain.len() > 1 && !chain[0].combo.is_empty();
    // A model at rest is asked only when none of the others has made it, and one of a
    // combo that cannot read all of this only behind those that can.
    let size = if in_combo { crate::context::estimate_tokens(system_prompt) + crate::context::messages_tokens(messages) + crate::context::estimate_tokens(&json!(tools).to_string()) } else { 0 };
    // (With room for the answer: the conversation is cut in time for the one it is fitted
    // to, for any other as much has to be left as would be then.)
    let fitted = lead(chain);
    let room = |rt: &ResolvedModelRuntime| 1_024 + if std::ptr::eq(rt, &chain[fitted]) { 0 } else { (rt.context_window_tokens as usize / 5).min(20_000) };
    let small = |rt: &ResolvedModelRuntime| in_combo && rt.context_window_tokens > 0 && size + room(rt) > rt.context_window_tokens as usize;
    let mut order: Vec<usize> = (0..chain.len()).collect();
    order.sort_by_key(|i| (small(&chain[*i]), health.resting(&chain[*i])));
    if in_combo && begins == Begins::Turn && order[0] != 0 {
        let (first, now) = (model_label(&chain[0]), model_label(&chain[order[0]]));
        let _ = chunk_tx.send(StreamChunk::Notice(if small(&chain[0]) {
            say!("{first} reads only {} tokens, too few for this chat — using {now}", "{first} chỉ đọc được {} token, không đủ cho chat này — dùng {now}", chain[0].context_window_tokens)
        } else {
            say!("{first} has failed a moment ago and rests — using {now}", "{first} vừa lỗi nên đang tạm nghỉ — dùng {now}")
        }));
    }
    // The beginning of an answer whose model broke off.
    let mut half: Option<(LlmResponse, usize)> = None;
    // The error of the one with the largest window that the conversation is too long for.
    let mut too_long: Option<(u64, ProviderError)> = None;
    // Of those whose trouble may pass, and that were given up early because others were
    // there, the one that is back soonest: it is asked once more at the end.
    let mut soonest: Option<(Duration, usize)> = None;
    let mut went_round = false;
    let mut at = 0;
    while at < order.len() {
        let idx = order[at];
        at += 1;
        let (rt, behind) = (&chain[idx], &order[at..]);
        // (One that is at rest, or cannot read this, is no reason to give this one up early.)
        let others_left = if health.resting(rt) { !behind.is_empty() } else { behind.iter().any(|i| !health.resting(&chain[*i]) && !small(&chain[*i])) };
        if let Some(prev) = &last_err {
            let _ = chunk_tx.send(StreamChunk::Reset);
            let _ = chunk_tx.send(StreamChunk::Notice(say!("{} — switching to {}", "{} — chuyển sang {}", short_error(prev), model_label(rt))));
        }
        // (In a combo the next one takes over instead of waiting for this one for ever.)
        let persistent = retry_mode == "persistent" && !(others_left && in_combo);
        let call = Call { http, persistent, others: others_left, system_prompt, messages, tools, held, signs, begins, chunk_tx: &chunk_tx };
        match call_model(&call, rt, &mut cancel_rx).await {
            Ok(mut resp) => {
                let broke = resp.broke_off.clone().filter(|e| in_combo && !behind.is_empty() && !e.ends_there() && e.kind != ErrorKind::Cancelled);
                if let Some(mut e) = broke {
                    // Half an answer: another one writes it whole.
                    health.record_failure(rt, &e);
                    // (The newest half is the one that stands on the screen.)
                    if let Some((old, i)) = half.replace((resp, idx)) {
                        others.push((i, all_of(old)));
                    }
                    e.at = idx;
                    last_err = Some(e);
                    continue;
                }
                let silent = in_combo && !rt.may_be_silent && resp.broke_off.is_none() && resp.tool_calls.is_empty() && resp.content.trim().is_empty();
                if silent && (!behind.is_empty() || small(rt)) {
                    // All its room went into thinking. Another one may have more, and for
                    // the last one the caller makes some.
                    let mut e = ProviderError::new(ErrorKind::OutputCap, say!("no room was left for an answer", "không còn chỗ để viết câu trả lời"));
                    e.at = idx;
                    if !behind.is_empty() {
                        health.record_failure(rt, &e);
                        others.push((idx, all_of(resp)));
                        last_err = Some(e);
                        continue;
                    }
                    e = ProviderError { kind: ErrorKind::Overflow, limit: Some(Limit::Window(rt.context_window_tokens as u64)), spent: all_of(resp), others, ..e };
                    return Err(e);
                }
                health.record_success(rt);
                if let Some((h, i)) = half {
                    others.push((i, all_of(h)));
                }
                resp.others = others;
                if let Some(e) = &mut resp.broke_off {
                    e.at = idx;
                }
                return Ok((resp, idx));
            }
            Err(mut e) => {
                e.at = idx;
                e.others = others.clone();
                if e.kind == ErrorKind::Cancelled {
                    return Err(e);
                }
                if matches!(e.kind, ErrorKind::Overflow | ErrorKind::TooLarge) {
                    // The caller makes it shorter, unless another one can read all of it.
                    let window = |rt: &ResolvedModelRuntime| rt.context_window_tokens as u64;
                    // (Without a number it is this very size that was too much.)
                    let takes = match e.limit {
                        Some(Limit::Window(n)) => n.min(window(rt)),
                        _ => window(rt).min(size as u64),
                    };
                    let larger = |i: &usize| e.kind == ErrorKind::TooLarge || window(&chain[*i]) > takes;
                    let goes_on = behind.iter().any(larger);
                    if !in_combo {
                        return Err(e);
                    }
                    if goes_on && e.kind == ErrorKind::Overflow && e.limit.is_none() && takes < window(rt) {
                        // The next step of the turn need not ask it again.
                        // (No model that can hold a conversation reads less than this.)
                        model_limits::learn_window(rt, takes.max(4_096));
                    }
                    if !e.spent.is_empty() {
                        others.push((idx, e.spent.clone()));
                    }
                    last_err = Some(e.clone());
                    if too_long.as_ref().is_none_or(|(n, _)| takes > *n) {
                        too_long = Some((takes, e));
                    }
                    if goes_on {
                        continue;
                    }
                    // Those behind it read no more than this one.
                    at = order.len();
                } else {
                    health.record_failure(rt, &e);
                    if !e.spent.is_empty() {
                        others.push((idx, e.spent.clone()));
                    }
                    let passes = matches!(e.kind, ErrorKind::RateLimited | ErrorKind::Server | ErrorKind::Network) && others_left && !small(rt);
                    let wait = e.retry_after.unwrap_or(Duration::from_secs(5));
                    if passes && wait <= LONGEST_WAIT && soonest.is_none_or(|(s, _)| wait < s) {
                        soonest = Some((wait, idx));
                    }
                    last_err = Some(e);
                }
            }
        }
        // All of them have failed, and one of them only needs a moment: round once more,
        // with all the patience one alone would get.
        if at == order.len() && in_combo && !went_round {
            if let Some((wait, idx)) = soonest {
                went_round = true;
                let wait = wait + pause(0) / 4;
                let secs = wait.as_secs_f64().round().max(1.0);
                let _ = chunk_tx.send(StreamChunk::Notice(say!("No model of the combo answers — asking {} again in {secs} s", "Chưa model nào trong combo trả lời được — hỏi lại {} sau {secs} giây", model_label(&chain[idx]))));
                if !sleep_or_cancel(wait, &mut cancel_rx).await {
                    return Err(ProviderError { at: idx, others, ..ProviderError::cancelled() });
                }
                order.push(idx);
            }
        }
    }
    // Better than an error: what one of them had written already.
    if let Some((mut resp, idx)) = half {
        resp.others = others;
        if let Some(e) = &mut resp.broke_off {
            e.at = idx;
        }
        return Ok((resp, idx));
    }
    if let Some((_, mut e)) = too_long {
        others.retain(|(i, _)| *i != e.at);
        e.others = others;
        return Err(e);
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
    let r = call_with_recovery(http, health, chain, "standard", system_prompt, messages, tools, &[], tx, cancel_rx).await;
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
    let (mut u, spent, others, at) = match &r {
        Ok((resp, i)) => (resp.usage.clone(), &resp.spent, &resp.others, *i),
        Err(e) => (LlmUsage::default(), &e.spent, &e.others, e.at),
    };
    u.add(spent);
    book(state, source, chain, others);
    if let Some(rt) = chain.get(at) {
        book_one(state, source, rt, &u, r.is_err(), started.elapsed());
    }
    r
}

/// Writes down what models used up that another one had to stand in for
/// ([`LlmResponse::others`]).
pub fn book(state: &crate::state::AppState, source: &str, chain: &[ResolvedModelRuntime], others: &[(usize, LlmUsage)]) {
    for (i, u) in others {
        if let Some(rt) = chain.get(*i) {
            book_one(state, source, rt, u, true, Duration::ZERO);
        }
    }
}

pub fn book_one(state: &crate::state::AppState, source: &str, rt: &ResolvedModelRuntime, u: &LlmUsage, failed: bool, took: Duration) {
    let _ = state.db.lock().unwrap().record_usage(&rt.provider_name, &rt.model, source, u.prompt_tokens, u.completion_tokens, u.cache_read_tokens, u.cache_write_tokens, failed, took.as_millis() as i64);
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

    /// A combo is chosen like a model and stands for all of its models, in their order.
    #[test]
    fn a_combo_is_a_chain_of_its_models() {
        use crate::config::{add_combo, combo_models, model_choices, remove_model, set_main_model, COMBO};
        let mut cfg = Config::default();
        let mk = |m: &str| crate::config::ModelPresetConfig { model: m.into(), provider: "openai".into(), ..Default::default() };
        ["a", "b", "c", "d"].iter().for_each(|n| _ = cfg.agents.defaults.model_presets.insert(n.to_string(), mk(&format!("m-{n}"))));
        assert!(set_main_model(&mut cfg, "d"));
        let names = |all: &[&str]| all.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let combo = add_combo(&mut cfg, " Nhanh/rẻ ", &names(&["b", "a", "gone"])).unwrap();
        assert_eq!((combo.as_str(), add_combo(&mut cfg, "", &names(&["c"])).as_deref(), add_combo(&mut cfg, "a", &names(&["c"])).as_deref()), ("Nhanh-rẻ", Some("Combo 1"), Some("a 2")));
        assert_eq!((add_combo(&mut cfg, "x", &[]), add_combo(&mut cfg, "x", &names(&["gone", "Combo 1"]))), (None, None));
        // It is kept as it is written down.
        let cfg: Config = serde_json::from_value(serde_json::to_value(&cfg).unwrap()).unwrap();
        let models = |cfg: &Config, name: &str| model_chain(cfg, Some(name)).iter().map(|r| r.model.clone()).collect::<Vec<_>>();
        assert_eq!((models(&cfg, &combo), models(&cfg, "a")), (names(&["m-b", "m-a"]), names(&["m-a"])));
        assert!(model_chain(&cfg, Some(&combo)).iter().all(|r| r.combo == combo) && model_chain(&cfg, Some("a"))[0].combo.is_empty());
        let listed: Vec<(String, String)> = model_choices(&cfg).into_iter().map(|c| (c.name, c.provider)).collect();
        assert_eq!(listed[..3].iter().map(|(n, p)| (n.as_str(), p.as_str())).collect::<Vec<_>>(), [("a 2", COMBO), ("Combo 1", COMBO), ("Nhanh-rẻ", COMBO)]);
        assert_eq!(crate::config::find_model_choice(&cfg, "nhanh-RẺ").map(|c| c.name).as_deref(), Some("Nhanh-rẻ"));
        // As the main one it is what every chat runs on, and behind a model it stands in with all of its own.
        let mut all = cfg.clone();
        assert!(set_main_model(&mut all, &combo) && all.agents.defaults.model == "m-b");
        assert_eq!(model_chain(&all, None).iter().map(|r| r.model.as_str()).collect::<Vec<_>>(), ["m-b", "m-a"]);
        all.agents.defaults.fallback_models = vec![json!(combo)];
        assert_eq!(models(&all, "c"), names(&["m-c", "m-b", "m-a"]));
        // Taken apart: who was on it goes on with its first model, not with just any.
        let mut apart = all.clone();
        remove_model(&mut apart, &combo);
        assert_eq!(crate::config::main_model(&apart).as_deref(), Some("b"));
        // The chat is fitted to the first one with room for real work.
        let windows = |w: &[u32]| {
            let mut chain = model_chain(&cfg, Some(&combo));
            chain.resize(w.len(), chain[0].clone());
            chain.iter_mut().zip(w).for_each(|(rt, w)| rt.context_window_tokens = *w);
            lead(&chain)
        };
        assert_eq!((windows(&[128_000, 1_000_000]), windows(&[8_000, 128_000, 1_000_000]), windows(&[8_000, 32_000, 32_000]), windows(&[8_000])), (0, 1, 1, 0));
        // A model that is removed leaves it, and the last one takes it along.
        remove_model(&mut all, "b");
        assert_eq!((combo_models(&all, &combo), all.agents.defaults.model.as_str(), crate::config::main_model(&all).as_deref()), (names(&["a"]), "m-a", Some("Nhanh-rẻ")));
        remove_model(&mut all, "a");
        assert!(!all.agents.defaults.model_presets.contains_key(&combo));
        assert!(crate::config::main_model(&all).is_some_and(|m| m != combo));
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
        let call = Call { http: &http, persistent: false, others: false, system_prompt: "", messages: &[], tools: &[], held: &[], signs: false, begins: Begins::Nothing, chunk_tx: &tx };
        let body = json!({"error": {"message": "Unsupported value: 'reasoning_effort' does not support 'xhigh' with this model. Supported values are: 'low', 'medium', and 'high'.", "type": "invalid_request_error", "param": "reasoning_effort", "code": "unsupported_value"}}).to_string();
        let err = ProviderError { body: body.clone(), ..ProviderError::new(ErrorKind::BadRequest, "Unsupported value") };
        let sent = Sent::of(&rt);
        assert!(repair(&call, &mut rt, &mut Vec::new(), &err, &sent));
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
        // The preset's own level is refused as well: the next one it names, and
        // the field stays.
        let sent = Sent::of(&rt);
        assert!(repair(&call, &mut rt, &mut Vec::new(), &err, &sent));
        assert_eq!(rt.reasoning_effort.as_deref(), Some("medium"));
        assert!(!model_limits::refused(&rt).contains("reasoning_effort"));
    }

    #[test]
    fn a_failing_model_gets_a_rest() {
        let h = ModelHealth::default();
        let rt = resolve_model_runtime(&Config::default(), None);
        let e = ProviderError::new(ErrorKind::BadRequest, "x");
        for _ in 0..FAILURES_BEFORE_REST {
            assert!(!h.resting(&rt));
            h.record_failure(&rt, &e);
        }
        assert!(h.resting(&rt));
        h.record_success(&rt);
        assert!(!h.resting(&rt));
        // An empty account is not asked again and again, nor is a server that is down,
        // a key that is refused or a model that is gone.
        for kind in [ErrorKind::Quota, ErrorKind::Server, ErrorKind::Network, ErrorKind::Auth, ErrorKind::NoModel] {
            h.record_failure(&rt, &ProviderError::new(kind, "x"));
            assert!(h.resting(&rt), "{kind:?}");
            h.clear();
            assert!(!h.resting(&rt));
        }
        // Longer each time.
        let left = |h: &ModelHealth| h.inner.lock().unwrap()[&model_key(&rt)].1.unwrap().duration_since(Instant::now()).as_secs();
        let server = ProviderError::new(ErrorKind::Server, "x");
        let rests: Vec<u64> = (0..6).map(|_| { h.record_failure(&rt, &server); left(&h) + 1 }).collect();
        assert_eq!(rests, [60, 120, 240, 480, 600, 600]);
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

    /// Answers request `i` with `script(i, body)`: a status and a body (an SSE
    /// body when 200). One that begins with "HOLD " never ends.
    async fn server(script: impl Fn(usize, &Value) -> (u16, String) + Send + Sync + 'static) -> (String, Log) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let log: Log = Default::default();
        let seen = log.clone();
        let script = Arc::new(script);
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (seen, script) = (seen.clone(), script.clone());
                // Each for itself: two requests may be on their way at once.
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 16_384];
                    let body = loop {
                        let n = s.read(&mut tmp).await.unwrap_or(0);
                        buf.extend_from_slice(&tmp[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            if n == 0 {
                                return;
                            }
                            continue;
                        };
                        let len: usize = head.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
                        if body.len() >= len || n == 0 {
                            break serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
                        }
                    };
                    let i = {
                        let mut all = seen.lock().unwrap();
                        all.push(body.clone());
                        all.len() - 1
                    };
                    let (status, text) = script(i, &body);
                    if let Some(text) = text.strip_prefix("HOLD ") {
                        let _ = s.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{text}").as_bytes()).await;
                        // Until the other side has had enough.
                        while s.read(&mut tmp).await.is_ok_and(|n| n > 0) {}
                        return;
                    }
                    let kind = if status == 200 { "text/event-stream" } else { "application/json" };
                    let _ = s.write_all(format!("HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len()).as_bytes()).await;
                    let _ = s.shutdown().await;
                });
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
        watched(chain, &[]).await.0
    }

    /// With what is on the screen in the end, and what the user is told.
    /// `more`: messages behind the usual ones.
    async fn watched(chain: &[ResolvedModelRuntime], more: &[Value]) -> (Result<(LlmResponse, usize), ProviderError>, String, Vec<String>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_keep, cancel) = watch::channel(false);
        let tools = [json!({"type": "function", "function": {"name": "write_file", "parameters": {"type": "object"}}})];
        let msgs: Vec<Value> = [json!({"role": "user", "content": "hi"}), json!({"role": "assistant", "content": "x", "thinking_blocks": [1]}), json!({"role": "user", "content": "go"})].into_iter().chain(more.iter().cloned()).collect();
        let r = call_with_recovery(&reqwest::Client::new(), &ModelHealth::default(), chain, "auto", "s", &msgs, &tools, &[], tx, cancel).await;
        let (mut shown, mut told) = (String::new(), Vec::new());
        while let Ok(c) = rx.try_recv() {
            match c {
                StreamChunk::TextDelta(t) => shown.push_str(&t),
                StreamChunk::Reset => shown.clear(),
                StreamChunk::Notice(n) => told.push(n),
                StreamChunk::ReasoningDelta(_) => {}
            }
        }
        (r, shown, told)
    }

    /// The same server under a name that does not count as one on this PC.
    fn relay(base: &str, model: &str) -> ResolvedModelRuntime {
        let mut c = Config::default();
        c.agents.defaults.provider = "box".into();
        c.agents.defaults.model = model.into();
        c.providers.insert("box".into(), crate::config::ProviderConfig { api_key: Some("k".into()), api_base: Some(base.replace("127.0.0.1", "127.1")), ..Default::default() });
        resolve_model_runtime(&c, None)
    }

    fn field(log: &Log, name: &str) -> Vec<Value> {
        log.lock().unwrap().drain(..).map(|b| b[name].clone()).collect()
    }

    #[tokio::test]
    async fn the_first_message_works_whatever_output_the_server_allows() {
        const OPENAI: &str = r#"{"error":{"message":"Invalid 'max_tokens': integer above maximum value. Expected a value <= 65536, but got 256000 instead.","param":"max_tokens","code":"integer_above_max_value"}}"#;
        const PYDANTIC: &str = r#"{"detail":[{"type":"less_than_equal","loc":["body","max_tokens"],"msg":"Input should be less than or equal to 65536","input":256000,"ctx":{"le":65536}}]}"#;
        const NO_NUMBER: &str = r#"{"code":20015,"message":"The parameter is invalid. Please check again. max_tokens is too large","data":null}"#;
        const NO_REASON: &str = r#"{"error":{"message":"bad response status code 400 (request id: 2026)","type":"upstream_error","code":"bad_response_status_code"}}"#;
        const AHEAD: &str = r#"{"error":{"message":"预扣费额度失败, 用户剩余额度: ＄0.5, 需要预扣费额度: ＄2.0","type":"new_api_error","code":"insufficient_user_quota"}}"#;
        for (status, error, allows, sent) in [
            (400, OPENAI, 65_536, vec![256_000, 65_536]),
            (500, OPENAI, 65_536, vec![256_000, 65_536]),
            (422, PYDANTIC, 65_536, vec![256_000, 65_536]),
            (400, NO_NUMBER, 65_536, vec![256_000, 64_000]),
            (400, NO_NUMBER, 5_000, vec![256_000, 64_000, 32_000, 16_000, 8_000, 4_000]),
            (400, NO_REASON, 65_536, vec![256_000, 64_000]),
            (400, NO_REASON, 8_192, vec![256_000, 64_000, 8_000]),
            (403, AHEAD, 40_000, vec![256_000, 64_000, 32_000]),
        ] {
            let (base, log) = server(move |_, b| if b["max_tokens"].as_u64() > Some(allows) { (status, error.into()) } else { says("Chào bạn!", "stop") }).await;
            let mut rt = relay(&base, FLASH);
            let (r, _, told) = watched(&[rt.clone()], &[]).await;
            assert_eq!(r.expect(error).0.content, "Chào bạn!");
            assert_eq!((field(&log, "max_tokens"), told), (sent.iter().map(|n| json!(n)).collect(), vec![]), "{status} {error}");
            // Remembered: the next message goes through at once.
            model_limits::refresh(&mut rt);
            run(&[rt]).await.unwrap();
            assert_eq!(field(&log, "max_tokens"), [json!(sent.last())], "{status} {error}");
        }
        // It was something else: the error is told, and nothing is remembered.
        let (base, log) = server(|_, _| (400, NO_REASON.into())).await;
        let mut rt = relay(&base, FLASH);
        assert_eq!(run(&[rt.clone()]).await.unwrap_err().kind, ErrorKind::BadRequest);
        assert_eq!(field(&log, "max_tokens"), [256_000, 64_000, 8_000]);
        model_limits::refresh(&mut rt);
        assert_eq!(rt.max_tokens, 256_000);
        // What the user set is not touched without a reason.
        rt.output_auto = false;
        assert!(run(&[rt]).await.is_err() && log.lock().unwrap().len() == 1);
        // A 500 is tried once more as it is, and then with less.
        let (base, log) = server(|_, b| if b["max_tokens"].as_u64() > Some(65_536) { (500, r#"{"error":{"message":"openai_error","type":"bad_response_status_code"}}"#.into()) } else { says("ok", "stop") }).await;
        run(&[relay(&base, FLASH)]).await.unwrap();
        assert_eq!(field(&log, "max_tokens"), [256_000, 256_000, 64_000]);
        // The input takes its share of the window: the rest is asked for, and the conversation stays.
        let (base, log) = server(|_, b| {
            let max = b["max_tokens"].as_u64().unwrap();
            if max + 5_200 > 131_072 { (422, format!(r#"{{"error":"Input validation error: `inputs` tokens + `max_new_tokens` must be <= 131072. Given: 5200 `inputs` tokens and {max} `max_new_tokens`","error_type":"validation"}}"#)) } else { says("ok", "stop") }
        }).await;
        let mut rt = relay(&base, FLASH);
        run(&[rt.clone()]).await.unwrap();
        assert_eq!(field(&log, "max_tokens"), [256_000, 125_808]);
        model_limits::refresh(&mut rt);
        assert_eq!((rt.context_window_tokens, rt.max_tokens), (131_072, 65_536));
    }

    #[tokio::test]
    async fn a_refused_level_gives_way_to_the_nearest_one() {
        for error in [
            r#"{"error":{"message":"Failed to deserialize the JSON body into the target type: reasoning_effort: unknown variant `xhigh`, expected one of `low`, `medium`, `high`, `max` at line 1 column 20"}}"#,
            r#"{"error":{"message":"Unsupported value: 'xhigh' is not supported with the 'deepseek-v4-1-flash' model. Supported values are: 'low', 'medium', and 'high'.","param":"reasoning_effort","code":"unsupported_value"}}"#,
            r#"{"object":"error","message":"1 validation error:\n  {'type': 'literal_error', 'loc': ('body', 'reasoning_effort'), 'msg': \"Input should be 'low', 'medium' or 'high'\", 'input': 'xhigh'}","code":400}"#,
            // The field stands beside the text, or nowhere.
            r#"{"error":{"message":"Invalid value: 'xhigh'. Supported values are: 'low', 'medium', and 'high'.","param":"reasoning_effort","code":"invalid_value"}}"#,
            r#"{"error":{"message":"Invalid value: 'xhigh'. Supported values are: 'low', 'medium', and 'high'. (request id: 2026)","param":"","type":"upstream_error"}}"#,
            r#"{"error":{"message":"invalid reasoning_effort: xhigh"}}"#,
        ] {
            let (base, log) = server(move |_, b| if b["reasoning_effort"] == "xhigh" { (400, error.into()) } else { says("ok", "stop") }).await;
            let mut rt = relay(&base, FLASH);
            (rt.reasoning_effort, rt.preset_effort) = (Some("xhigh".into()), Some("xhigh".into()));
            let (r, _, told) = watched(&[rt.clone()], &[]).await;
            r.unwrap();
            assert!(log.lock().unwrap().iter().all(|b| b["max_tokens"] == 256_000), "it is not about the output: {error}");
            assert_eq!(field(&log, "reasoning_effort"), ["xhigh", "high"], "{error}");
            assert!(told.len() == 1 && told[0].contains("xhigh") && told[0].contains("high\""), "{told:?}");
            // For the hour: at once, and without a word.
            let (r, _, told) = watched(&[rt.clone()], &[]).await;
            r.unwrap();
            assert_eq!((field(&log, "reasoning_effort"), told), (vec![json!("high")], vec![]));
            // Only this level is left out.
            assert!(!model_limits::refused(&rt).contains("reasoning_effort"));
            rt.reasoning_effort = Some("low".into());
            run(&[rt]).await.unwrap();
            assert_eq!(field(&log, "reasoning_effort"), ["low"]);
        }
        // One after the other: the turn's own chain still holds the first.
        let (base, log) = server(|_, b| match b["reasoning_effort"].as_str() {
            Some(l @ ("xhigh" | "high" | "max")) => (400, format!(r#"{{"error":{{"message":"reasoning_effort {l} is not available on this server"}}}}"#)),
            _ => says("ok", "stop"),
        })
        .await;
        let mut rt = relay(&base, FLASH);
        (rt.reasoning_effort, rt.preset_effort) = (Some("xhigh".into()), Some("xhigh".into()));
        run(&[rt.clone()]).await.unwrap();
        let sent = field(&log, "reasoning_effort");
        assert!(sent.len() <= 5 && sent.last().is_some_and(|l| l != "none"), "{sent:?}");
        run(&[rt]).await.unwrap();
        assert_eq!(field(&log, "reasoning_effort"), [sent.last().unwrap().clone()]);
        // The field itself is unknown: without it, and the user hears that.
        let (base, log) = server(|_, b| if b.get("reasoning_effort").is_some() { (400, r#"{"error":{"message":"Unknown parameter: 'reasoning_effort'.","param":"reasoning_effort","code":"unknown_parameter"}}"#.into()) } else { says("ok", "stop") }).await;
        let mut rt = relay(&base, FLASH);
        (rt.reasoning_effort, rt.preset_effort) = (Some("xhigh".into()), Some("xhigh".into()));
        let (r, _, told) = watched(&[rt.clone()], &[]).await;
        r.unwrap();
        assert_eq!((field(&log, "reasoning_effort"), told.len()), (vec![json!("xhigh"), Value::Null], 1));
        let (r, _, told) = watched(&[rt], &[]).await;
        r.unwrap();
        assert_eq!((field(&log, "reasoning_effort"), told.len()), (vec![Value::Null], 0));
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

    /// Both went out before the server's refusal was known.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requests_side_by_side_are_both_mended() {
        let both_here = std::sync::Barrier::new(2);
        let (base, log) = server(move |i, b| {
            if i < 2 {
                both_here.wait();
            }
            if b.get("temperature").is_none() {
                return says("fine", "stop");
            }
            (400, json!({"error": {"message": "Unsupported parameter: 'temperature' is not supported with this model.", "param": "temperature"}}).to_string())
        })
        .await;
        let chain = [runtime(&base, "picky")];
        let (a, b) = tokio::join!(run(&chain), run(&chain));
        assert_eq!((a.unwrap().0.content, b.unwrap().0.content), ("fine".to_string(), "fine".to_string()));
        assert_eq!(log.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn a_model_without_tools_still_talks() {
        // Ollama, Google, Groq, Together, and one more.
        for error in [
            "registry.ollama.ai/library/gemma:2b does not support tools",
            "Function calling is not enabled for models/gemma-3-27b-it",
            "`tool calling` is not supported with this model",
            "google/gemma-2-9b-it is not supported for function calling",
            "'tools' is not supported for this model",
        ] {
            let (base, log) = server(move |_, b| if b.get("tools").is_some() { (400, json!({"error": {"message": error}}).to_string()) } else { says("hello", "stop") }).await;
            assert_eq!(run(&[runtime(&base, "gemma:2b")]).await.unwrap().0.content, "hello", "{error}");
            assert_eq!(log.lock().unwrap().len(), 2);
        }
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

    /// Words, and the stream ends in order without saying why the reply did.
    fn no_reason(text: &str) -> (u16, String) {
        sse(&[json!({"choices": [{"delta": {"content": text}}]})])
    }

    /// The same, and the connection just ends.
    fn closes(text: &str) -> (u16, String) {
        (200, format!("data: {}\n\n", json!({"choices": [{"delta": {"content": text}}]})))
    }

    /// A relay closes its stream in order although its own server broke off.
    #[tokio::test]
    async fn an_end_without_a_reason_is_none_where_a_reason_is_given() {
        let (base, log) = server(|i, _| match i {
            0 => says("x", "stop"),
            1 => no_reason("One two"),
            // Nothing at all: it gets a moment before the next try.
            2 => sse(&[]),
            3 => says(" three.", "stop"),
            4 => sse(&[json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "write_file", "arguments": "{\"path\": \"a.t"}}]}}]})]),
            _ => calls("{\"path\": \"a.txt\"}", "tool_calls"),
        })
        .await;
        let rt = runtime(&base, "m");
        assert_eq!(run(&[rt.clone()]).await.unwrap().0.content, "x");
        let t = Instant::now();
        let (r, shown, _) = watched(&[rt.clone()], &[]).await;
        let r = r.unwrap().0;
        assert_eq!((r.content.as_str(), shown.as_str(), r.broke_off.is_none(), log.lock().unwrap().len()), ("One two three.", "One two three.", true, 4));
        assert_eq!(messages(&log, 2).last().unwrap()["content"], CONTINUE_CUT);
        assert!(t.elapsed() >= Duration::from_millis(800));
        // Half a call is asked for again.
        assert_eq!(run(&[rt]).await.unwrap().0.tool_calls[0].arguments, "{\"path\": \"a.txt\"}");
        // One that never gives a reason is believed: one request for an answer.
        let (base, log) = server(|_, _| no_reason("done")).await;
        for n in 1..=2 {
            let r = run(&[runtime(&base, "m")]).await.unwrap().0;
            assert_eq!((r.content.as_str(), r.broke_off.is_none(), log.lock().unwrap().len()), ("done", true, n));
        }
        // Nor does one that gives it only with a call.
        let (base, log) = server(|i, _| if i == 0 { calls("{}", "tool_calls") } else { no_reason("done") }).await;
        run(&[runtime(&base, "m")]).await.unwrap();
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "done");
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    /// A bad minute of a server that else says when it is done changes nothing.
    #[tokio::test]
    async fn two_broken_replies_do_not_switch_the_protection_off() {
        for torn in [closes as fn(&str) -> (u16, String), no_reason] {
            let (base, log) = server(move |i, _| match i {
                0 => says("ok", "stop"),
                1 => torn("One"),
                2 => torn(" two"),
                3 => says(" three.", "stop"),
                4 => torn("Four"),
                _ => says(" five.", "stop"),
            })
            .await;
            let rt = runtime(&base, "m");
            run(&[rt.clone()]).await.unwrap();
            assert_eq!(run(&[rt.clone()]).await.unwrap().0.content, "One two three.");
            assert!(!never_ends(&rt) && model_limits::says_why(&rt));
            assert_eq!(run(&[rt]).await.unwrap().0.content, "Four five.");
            assert_eq!(log.lock().unwrap().len(), 6);
        }
    }

    /// The rest is asked for again and again and does not come to its end: what
    /// is there is shown, and the user hears that it is not all.
    #[tokio::test]
    async fn an_answer_that_never_gets_to_its_end_says_so() {
        // The server gave a reason before, and then no more.
        let (base, log) = server(|i, _| if i == 0 { says("ok", "stop") } else { no_reason(&format!(" part {i}")) }).await;
        let rt = runtime(&base, "m");
        run(&[rt.clone()]).await.unwrap();
        let r = run(&[rt.clone()]).await.unwrap().0;
        assert_eq!((r.content.as_str(), r.broke_off.map(|e| e.kind), log.lock().unwrap().len()), (" part 1 part 2 part 3 part 4 part 5", Some(ErrorKind::Server), 6));
        // It has changed its ways: from now on it is believed.
        let r = run(&[rt]).await.unwrap().0;
        assert_eq!((r.content.as_str(), r.broke_off.is_none(), log.lock().unwrap().len()), (" part 6", true, 7));
        // Longer than the model may write.
        let (base, _) = server(|i, _| says(&format!(" part {i}"), "length")).await;
        let e = run(&[runtime(&base, "m")]).await.unwrap().0.broke_off.expect("the reason");
        assert_eq!(e.kind, ErrorKind::OutputCap);
        assert_eq!(e.for_user("Relay", "m"), e.message, "not as if the provider had refused it");
        // Ended by the safety filter in the middle.
        let (base, log) = server(|_, _| says("One two", "content_filter")).await;
        let r = run(&[runtime(&base, "m")]).await.unwrap().0;
        assert_eq!((r.content.as_str(), r.broke_off.map(|e| e.kind), log.lock().unwrap().len()), ("One two", Some(ErrorKind::Refused), 1));
    }

    /// Its replies break off, and then nothing more comes, or half a thought: it
    /// has trouble, and is known as one that says why its answers end all the same.
    #[tokio::test]
    async fn trouble_is_not_taken_for_a_habit() {
        let thought = [json!({"choices": [{"delta": {"reasoning_content": "Go on with"}}]}), json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}})];
        for last in [sse(&[]), sse(&thought)] {
            let (base, log) = server(move |i, _| match i {
                0 => says("ok", "stop"),
                // The fourth time the rest is asked for.
                5 => last.clone(),
                1..=4 => no_reason(&format!(" part {i}")),
                6 => no_reason("Four"),
                _ => says(" five.", "stop"),
            })
            .await;
            let rt = runtime(&base, "m");
            run(&[rt.clone()]).await.unwrap();
            let r = run(&[rt.clone()]).await.unwrap().0;
            assert_eq!((r.content.as_str(), r.broke_off.map(|e| e.kind), log.lock().unwrap().len()), (" part 1 part 2 part 3 part 4", Some(ErrorKind::Server), 6));
            assert!(model_limits::says_why(&rt));
            let r = run(&[rt]).await.unwrap().0;
            assert_eq!((r.content.as_str(), r.broke_off.is_none(), log.lock().unwrap().len()), ("Four five.", true, 8));
        }
    }

    /// The server breaks off while the model still thinks. The model has
    /// forgotten nothing: the same request goes out again, after a pause, and
    /// then another model gets its chance.
    #[tokio::test]
    async fn half_a_thought_is_an_outage() {
        let (base, log) = server(|i, b| {
            if b["model"] == "backup" {
                return says("from backup", "stop");
            }
            if i == 0 { says("x", "stop") } else { sse(&[json!({"choices": [{"delta": {"reasoning_content": "Let me see"}}]})]) }
        })
        .await;
        let rt = runtime(&base, FLASH);
        run(&[rt.clone()]).await.unwrap();
        // Everything was said before: that makes no silence of it.
        let mut said = rt.clone();
        said.may_be_silent = true;
        let (alone, chain) = ([said], [rt, runtime(&base, "backup")]);
        let t = Instant::now();
        let (alone, chain) = tokio::join!(watched(&alone, &[]), run(&chain));
        let (alone, shown, told) = alone;
        assert_eq!((alone.unwrap_err().kind, shown.as_str(), told.len()), (ErrorKind::Server, "", 2));
        assert!(t.elapsed() >= Duration::from_secs(5), "an overload lasts longer than a moment");
        let (r, at) = chain.unwrap();
        assert_eq!((r.content.as_str(), at), ("from backup", 1));
        let sent: Vec<Value> = log.lock().unwrap().iter().filter(|b| b["model"] == FLASH).map(|b| b["messages"].clone()).collect();
        assert!(sent.len() == 7 && sent.iter().all(|m| *m == sent[0]), "{sent:?}");
    }

    /// The reply breaks off right behind the name of the tool: that is no call
    /// without arguments.
    #[tokio::test]
    async fn a_call_that_is_only_a_name_is_not_run() {
        let name = || sse(&[json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "write_file", "arguments": ""}}]}}]})]);
        let (once, log) = server(move |i, _| match i {
            0 => says("x", "stop"),
            1 => name(),
            _ => calls("{\"path\": \"a.txt\"}", "tool_calls"),
        })
        .await;
        let (always, all) = server(move |i, _| if i == 0 { says("x", "stop") } else { name() }).await;
        let (once, always) = ([runtime(&once, "m")], [runtime(&always, "m")]);
        run(&once).await.unwrap();
        run(&always).await.unwrap();
        let (once, always) = tokio::join!(run(&once), run(&always));
        assert_eq!((once.unwrap().0.tool_calls[0].arguments.as_str(), log.lock().unwrap().len()), ("{\"path\": \"a.txt\"}", 3));
        // Every time: an error is its answer, and not that it was too long.
        let mut r = always.unwrap().0;
        assert_eq!((r.tool_calls.len(), r.finish_reason.as_str(), all.lock().unwrap().len()), (1, "", 4));
        let tools = [json!({"type": "function", "function": {"name": "write_file", "parameters": {"type": "object", "properties": {"path": {}}}}})];
        let done = crate::turn_tools::prepare(&tools, &[], &mut r.tool_calls, r.finish_reason == "length");
        let e = done[0].error.as_deref().expect("nothing is run");
        assert!(e.contains("was cut off") && !e.contains("output limit"), "{e}");
    }

    #[test]
    fn only_a_tool_without_arguments_needs_none() {
        let tool = |name: &str, properties: Value| json!({"type": "function", "function": {"name": name, "parameters": {"type": "object", "properties": properties}}});
        let (tools, held) = ([tool("mcp_mail_check", json!({})), tool("list_dir", json!({"path": {}}))], [tool("mcp_mail_count", json!({}))]);
        let http = reqwest::Client::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let call = Call { http: &http, persistent: false, others: false, system_prompt: "", messages: &[], tools: &tools, held: &held, signs: false, begins: Begins::Nothing, chunk_tx: &tx };
        for (name, arguments, whole) in [("mcp_mail_check", "", true), ("mcp_mail_count", " ", true), ("list_dir", "", false), ("list_dir", "{}", true), ("list_dir", "{\"pa", false), ("nobody_knows", "", false)] {
            let c = crate::providers::ToolCall { id: "a".into(), name: name.into(), arguments: arguments.into(), extra: None };
            assert_eq!(calls_complete(&call, &LlmResponse { tool_calls: vec![c], ..Default::default() }), whole, "{name} {arguments}");
        }
        assert!(calls_complete(&call, &LlmResponse::default()));
    }

    /// Between the tries there is a pause, and after them another model gets
    /// its chance.
    #[tokio::test]
    async fn a_server_that_sends_nothing_has_failed() {
        let (base, log) = server(|_, b| {
            if b["model"] == "backup" {
                return says("from backup", "stop");
            }
            sse(&[json!({"choices": [{"delta": {"role": "assistant"}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})])
        })
        .await;
        let (alone, chain) = ([runtime(&base, "m")], [runtime(&base, "m"), runtime(&base, "backup")]);
        let t = Instant::now();
        let (alone, chain) = tokio::join!(run(&alone), run(&chain));
        assert_eq!(alone.unwrap_err().kind, ErrorKind::Server);
        assert!(t.elapsed() >= Duration::from_secs(5), "an overload lasts longer than a moment");
        let (r, at) = chain.unwrap();
        assert_eq!((r.content.as_str(), at), ("from backup", 1));
        assert_eq!(field(&log, "model").iter().filter(|m| **m == "m").count(), 6);
        // The model itself had nothing to say (that is counted): no fault of the server.
        let (base, log) = server(|_, _| paid("", "stop")).await;
        let r = run(&[runtime(&base, "m")]).await.unwrap().0;
        assert_eq!((r.content.as_str(), log.lock().unwrap().len()), ("", 3));
        // Everything was said before: silence is an end.
        let (base, log) = server(|_, _| says("", "stop")).await;
        let mut rt = runtime(&base, "m");
        rt.may_be_silent = true;
        assert!(run(&[rt]).await.is_ok() && log.lock().unwrap().len() == 1);
    }

    /// `[wait]` alone is a whole reply to somebody who speaks. For anybody else
    /// nothing was said: the model is asked again, and its words do not stand
    /// behind the sign.
    #[tokio::test]
    async fn a_sign_nobody_asked_for_is_no_reply() {
        let script = |i: usize, _: &Value| says(if i == 0 { "[wait]" } else { "mình nghe đây" }, "stop");
        let (base, log) = server(script).await;
        let (r, shown, told) = watched(&[runtime(&base, "m")], &[]).await;
        assert_eq!((r.unwrap().0.content.as_str(), shown.as_str(), told.len(), log.lock().unwrap().len()), ("mình nghe đây", "mình nghe đây", 1, 2));
        let (base, log) = server(script).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_keep, cancel) = watch::channel(false);
        let spoken = [json!({"role": "user", "content": "mình muốn"})];
        let r = call_for_turn(&reqwest::Client::new(), &ModelHealth::default(), &[runtime(&base, "m")], "auto", "s", &spoken, &[], &[], true, Begins::Nothing, tx, cancel).await;
        assert_eq!((r.unwrap().0.content.as_str(), log.lock().unwrap().len()), ("[wait]", 1));
    }

    #[tokio::test]
    async fn reasoning_the_provider_rejects_is_left_out() {
        let (base, log) = server(|i, _| if i == 0 { (400, r#"{"error":{"message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#.into()) } else { says("ok", "stop") }).await;
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "ok");
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    /// What a leaked call of DeepSeek V4.1 looks like, whole or broken.
    const LEAK: &str = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"write_file\">\n<｜DSML｜ parameter name=\"path\" string=\"true\">a.txt</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>";
    const BROKEN_LEAK: &str = "I write it.\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=write_file>\na.txt";
    const FLASH: &str = "deepseek-ai/deepseek-v4.1-flash-1017";

    fn thinks(thought: &str, text: &str) -> (u16, String) {
        sse(&[json!({"choices": [{"delta": {"reasoning_content": thought}}]}), json!({"choices": [{"delta": {"content": text}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})])
    }

    fn messages(log: &Log, i: usize) -> Vec<Value> {
        log.lock().unwrap()[i]["messages"].as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn a_leaked_call_is_run_or_asked_for_again() {
        let (base, log) = server(|_, _| says(LEAK, "stop")).await;
        let (r, _) = run(&[runtime(&base, FLASH)]).await.unwrap();
        assert_eq!((r.tool_calls[0].name.as_str(), r.content.as_str(), log.lock().unwrap().len()), ("write_file", "", 1));
        // Broken once: the model hears that nothing ran, behind what was sent before.
        let (base, log) = server(|i, _| if i == 0 { thinks("I need the file.", BROKEN_LEAK) } else { calls("{\"path\": \"a\"}", "tool_calls") }).await;
        let (r, _) = run(&[runtime(&base, FLASH)]).await.unwrap();
        assert_eq!((r.tool_calls.len(), r.leaked), (1, false));
        let (first, second) = (messages(&log, 0), messages(&log, 1));
        assert_eq!(second[..first.len()], first[..], "the prefix stays as it was");
        assert_eq!(second[first.len()..], [json!({"role": "assistant", "content": "", "reasoning_content": "I need the file."}), json!({"role": "user", "content": CALL_AGAIN})]);
        // Always broken: the user hears whose fault it is, and the next model gets its chance.
        let (base, log) = server(|_, b| if b["model"] == FLASH { says(BROKEN_LEAK, "stop") } else { says("from backup", "stop") }).await;
        let e = run(&[runtime(&base, FLASH)]).await.unwrap_err();
        assert!(e.lost_calls && log.lock().unwrap().len() == 3, "{e}");
        assert!(e.for_user("Relay", FLASH).contains("tool parser"));
        assert_eq!(run(&[runtime(&base, FLASH), runtime(&base, "rich")]).await.unwrap().0.content, "from backup");
    }

    #[tokio::test]
    async fn a_call_that_may_only_be_shown_is_asked_about() {
        let answer = format!("V4.1 viết lệnh gọi như sau:\n\n{LEAK}\n\nCòn V4 thì không có dấu cách.");
        // It was meant: the call comes again, as a real one.
        let a = answer.clone();
        let (base, log) = server(move |i, _| if i == 0 { thinks("I show it.", &a) } else { calls("{\"path\": \"a\"}", "tool_calls") }).await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.tool_calls.len(), 1);
        let (first, second) = (messages(&log, 0), messages(&log, 1));
        assert_eq!(second[..first.len()], first[..], "the prefix stays as it was");
        assert_eq!(second[first.len()..], [json!({"role": "assistant", "content": answer, "reasoning_content": "I show it."}), json!({"role": "user", "content": CALL_OR_TEXT})]);
        // It was shown, and comes in a code block.
        let fenced = answer.replace("<｜DSML｜ calls>\n<", "```\n<｜DSML｜ calls>\n<").replace("</｜DSML｜ calls>", "</｜DSML｜ calls>\n```");
        let (a, f) = (answer.clone(), fenced.clone());
        let (base, _) = server(move |i, _| says(if i == 0 { &a } else { &f }, "stop")).await;
        let (r, shown, _) = watched(&[runtime(&base, FLASH)], &[]).await;
        assert_eq!((r.unwrap().0.content, shown), (fenced.clone(), fenced));
        // The same again: it stands as text, and the user hears that nothing ran.
        let a = answer.clone();
        let (base, log) = server(move |_, _| says(&a, "stop")).await;
        let (r, shown, told) = watched(&[runtime(&base, FLASH)], &[]).await;
        let r = r.unwrap().0;
        assert_eq!((r.content.as_str(), shown.as_str(), r.tool_calls.len(), r.finish_reason.as_str()), (answer.as_str(), answer.as_str(), 0, "stop"));
        // One the limit cut off is told to go on.
        let a = answer.clone();
        let (base, log2) = server(move |i, _| if i < 2 { says(&a, "length") } else { says(" Hết.", "stop") }).await;
        assert_eq!((run(&[runtime(&base, FLASH)]).await.unwrap().0.content, log2.lock().unwrap().len()), (format!("{answer} Hết."), 3));
        assert!(log.lock().unwrap().len() == 2 && told.len() == 2 && (told[1].contains("nothing was run") || told[1].contains("không chạy gì")), "{told:?}");
    }

    /// "Write me the JSON of a call": it is shown, not run, when the model has
    /// another way to call.
    #[tokio::test]
    async fn json_that_was_asked_for_is_shown() {
        let sample = |name: &str| format!("```json\n{{\"name\":\"{name}\",\"arguments\":{{\"path\":\"a.txt\",\"content\":\"x\"}}}}\n```");
        let text = sample("write_file");
        let a = text.clone();
        let (base, log) = server(move |_, _| says(&a, "stop")).await;
        let (r, shown, told) = watched(&[runtime(&base, FLASH)], &[]).await;
        let r = r.unwrap().0;
        assert_eq!((r.content.as_str(), shown.as_str(), r.tool_calls.len(), log.lock().unwrap().len(), told.len()), (text.as_str(), text.as_str(), 0, 2, 2));
        assert_eq!(messages(&log, 1).last().unwrap()["content"], CALL_OR_TEXT);
        // One that has none makes its call.
        let r = run(&[runtime(&base, "gemma:2b")]).await.unwrap().0;
        assert_eq!((r.tool_calls.len(), log.lock().unwrap().len()), (1, 3));
    }

    #[tokio::test]
    async fn a_call_that_was_read_is_not_made() {
        let numbered = format!("1| line 1\n{}8| line 3\n", LEAK.lines().enumerate().map(|(i, l)| format!("{}| {l}\n", i + 2)).collect::<String>());
        let read = [
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\": \"log.txt\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "1", "content": numbered}),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "2", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\": \"other.txt\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "2", "content": "1| xyz\n"}),
        ];
        let answer = format!("Tệp chứa đoạn này:\n\n{LEAK}\n\nTôi không chạy nó.");
        let whole = |a: &str| (a.to_string(), vec![]);
        // At once, after a reply without words, and in the rest of a cut one.
        let a = answer.clone();
        let (base, log) = server(move |_, _| says(&a, "stop")).await;
        let (r, shown, told) = watched(&[runtime(&base, FLASH)], &read).await;
        assert_eq!((r.unwrap().0.tool_calls.len(), (shown, told), log.lock().unwrap().len()), (0, whole(&answer), 1));
        let a = answer.clone();
        let (base, _) = server(move |i, _| if i == 0 { thinks("The file holds a call.", "") } else { says(&a, "stop") }).await;
        let (r, shown, _) = watched(&[runtime(&base, FLASH)], &read).await;
        assert_eq!((r.unwrap().0.tool_calls.len(), shown), (0, answer.clone()));
        let (base, _) = server(|i, _| if i == 0 { says("Tệp chứa đoạn này:", "length") } else { says(&format!("\n\n{LEAK}\n\nTôi không chạy nó."), "stop") }).await;
        let (r, shown, _) = watched(&[runtime(&base, FLASH)], &read).await;
        assert_eq!((r.unwrap().0.tool_calls.len(), shown), (0, answer.clone()));
        // Its own call with other words is made, whatever was read.
        let (base, _) = server(|_, _| says(&LEAK.replace("a.txt", "b.txt"), "stop")).await;
        assert_eq!(watched(&[runtime(&base, FLASH)], &read).await.0.unwrap().0.tool_calls.len(), 1);
    }

    #[tokio::test]
    async fn an_example_that_goes_on_behind_the_cut_is_not_run() {
        let cut = |t: &str| (200, format!("data: {}\n\n", json!({"choices": [{"delta": {"content": t}}]})));
        for by_limit in [true, false] {
            let (base, log) = server(move |i, _| match i {
                0 if by_limit => says("Ví dụ một lệnh gọi:\n\n```xml\n", "length"),
                0 => cut("Ví dụ một lệnh gọi:\n\n```xml\n"),
                _ => says(&format!("{LEAK}\n```\nHết."), "stop"),
            })
            .await;
            let (r, shown, _) = watched(&[runtime(&base, FLASH)], &[]).await;
            let (r, want) = (r.unwrap().0, format!("Ví dụ một lệnh gọi:\n\n```xml\n{LEAK}\n```\nHết."));
            assert_eq!((r.tool_calls.len(), r.content.as_str(), shown.as_str(), log.lock().unwrap().len()), (0, want.as_str(), want.as_str(), 2));
        }
        // A call behind the cut that is meant is made.
        let (base, _) = server(|i, _| if i == 0 { says("Mình ghi", "length") } else { says(&format!(" tệp.\n\n{LEAK}"), "stop") }).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        assert_eq!((r.tool_calls.len(), r.content.as_str()), (1, "Mình ghi tệp."));
        // Cut right between two arguments: asked for again, with more room.
        let half = LEAK.split("\n</｜DSML｜ invoke>").next().unwrap();
        let (base, log) = server(move |i, _| if i == 0 { says(half, "length") } else { says(LEAK, "stop") }).await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.tool_calls.len(), 1);
        let sent = field(&log, "max_tokens");
        assert!(sent.len() == 2 && sent[1].as_u64() > sent[0].as_u64(), "{sent:?}");
    }

    /// A reply with what it cost: 100 tokens in, 10 out.
    fn paid(text: &str, finish: &str) -> (u16, String) {
        sse(&[json!({"choices": [{"delta": {"content": text}}]}), json!({"choices": [{"delta": {}, "finish_reason": finish}]}), json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}})])
    }

    #[tokio::test]
    async fn what_was_given_up_is_counted() {
        let tokens = |u: &LlmUsage| (u.prompt_tokens, u.completion_tokens);
        // Broken again and again, alone and with another model behind it.
        let (base, _) = server(|_, b| if b["model"] == FLASH { paid(BROKEN_LEAK, "stop") } else { paid("from backup", "stop") }).await;
        let e = run(&[runtime(&base, FLASH)]).await.unwrap_err();
        assert_eq!((tokens(&e.spent), e.others.len()), ((300, 30), 0));
        let (r, at) = run(&[runtime(&base, FLASH), runtime(&base, "rich")]).await.unwrap();
        assert_eq!((at, tokens(&r.usage), tokens(&r.spent)), (1, (100, 10), (0, 0)));
        assert_eq!(r.others.iter().map(|(i, u)| (*i, tokens(u))).collect::<Vec<_>>(), [(0, (300, 30))]);
        // Good in the end: the first tries belong to it.
        for first in [BROKEN_LEAK, "", "I write it now."] {
            let (base, _) = server(move |i, _| if i == 0 { paid(first, if first.ends_with("now.") { "tool_calls" } else { "stop" }) } else { paid("Done.", "stop") }).await;
            let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
            assert_eq!((r.content.as_str(), tokens(&r.usage), tokens(&r.spent)), ("Done.", (100, 10), (100, 10)), "{first}");
        }
        // The rest of a cut answer: its words count, its prompt was paid once more.
        let (base, _) = server(|i, _| if i == 0 { paid("One", "length") } else { paid(" two.", "stop") }).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        assert_eq!((r.content.as_str(), tokens(&r.usage), tokens(&r.spent)), ("One two.", (100, 20), (100, 0)));
        // Refused in the end.
        let (base, _) = server(|i, _| if i == 0 { paid(BROKEN_LEAK, "stop") } else { (400, r#"{"error":{"message":"messages: something is wrong"}}"#.into()) }).await;
        assert_eq!(tokens(&run(&[runtime(&base, FLASH)]).await.unwrap_err().spent), (100, 10));
        // Broken off by us, because it only repeated itself: nobody says what it cost.
        let stuck = format!("HOLD {}", format!("data: {}\n\n", json!({"choices": [{"delta": {"content": "I should check the file again to be sure. "}}]})).repeat(1_000));
        let (base, _) = server(move |i, _| if i == 0 { (200, stuck.clone()) } else { paid("Done.", "stop") }).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        assert!(r.content == "Done." && r.spent.prompt_tokens > 0 && r.spent.completion_tokens > 3_000, "{:?}", r.spent);
    }

    /// Nobody sees a file being written into a call. A model that gets stuck in
    /// it is stopped long before its output limit and asked once more.
    #[tokio::test]
    async fn a_model_stuck_in_a_call_is_stopped() {
        let piece = |args: &str| format!("data: {}\n\n", json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "write_file", "arguments": args}}]}}]}));
        let begun = piece(r#"{"path": "a.html", "content": ""#);
        let row = piece(r#"    <div class=\"row\"><span class=\"name\">Item</span><span class=\"price\">0</span></div>\n"#);
        let stuck = format!("HOLD {begun}{}", row.repeat(1_000));
        let again = stuck.clone();
        let (base, log) = server(move |i, _| if i == 0 { (200, again.clone()) } else { calls("{\"path\": \"a\"}", "tool_calls") }).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        assert_eq!((r.tool_calls.len(), r.tool_calls[0].arguments.as_str(), r.finish_reason.as_str()), (1, "{\"path\": \"a\"}", "tool_calls"));
        assert_eq!(messages(&log, 1).last().unwrap()["content"], STOPPED_REPEATING);
        assert!(r.spent.prompt_tokens > 0 && r.spent.completion_tokens > 10_000, "{:?}", r.spent);
        // It gets stuck again: half a call that nobody can run, and that is short.
        let (base, log) = server(move |_, _| (200, stuck.clone())).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        let args = &r.tool_calls[0].arguments;
        assert!(args.starts_with("{\"path\": \"a.html\"") && args.len() < 1_000 && serde_json::from_str::<Value>(args).is_err(), "{args}");
        assert_eq!((r.tool_calls.len(), r.finish_reason.as_str(), log.lock().unwrap().len()), (1, "stop", 2));
        // Stuck behind its last bracket: the call is made.
        let blanks = format!("HOLD {}{}", piece("{\"path\": \"a\"}"), piece("\n    ").repeat(2_000));
        let (base, log) = server(move |_, _| (200, blanks.clone())).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        assert_eq!((r.tool_calls[0].arguments.trim(), r.finish_reason.as_str(), log.lock().unwrap().len()), ("{\"path\": \"a\"}", "tool_calls", 1));
    }

    #[tokio::test]
    async fn a_long_file_in_a_call_goes_through() {
        // Different lines, and one table of zeros among them.
        let zeros = "0,0,0,0,0,0,0,0\n".repeat(1_000);
        let text: String = (0..4_000).map(|i| format!("    case {i}: return handle_{i}(value, {});\n", i * 7)).collect::<String>() + &zeros;
        assert!(text.len() > 150_000);
        let args = json!({"path": "a.rs", "content": text}).to_string();
        let pieces: String = args
            .as_bytes()
            .chunks(64)
            .map(|c| format!("data: {}\n\n", json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "write_file", "arguments": String::from_utf8_lossy(c)}}]}}]})))
            .collect();
        let body = format!("{pieces}data: {}\n\ndata: [DONE]\n\n", json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}));
        let (base, log) = server(move |_, _| (200, body.clone())).await;
        let r = run(&[runtime(&base, FLASH)]).await.unwrap().0;
        assert!(r.tool_calls[0].arguments == args && log.lock().unwrap().len() == 1, "{} of {}", r.tool_calls[0].arguments.len(), args.len());
    }

    #[tokio::test]
    async fn a_model_that_may_not_call_is_asked_for_words() {
        for call in [LEAK, "<｜DSML｜ calls>\n<｜DSML｜ invoke name=x>"] {
            let (base, log) = server(move |i, _| if i == 0 { says(call, "stop") } else { says("Here is what I found.", "stop") }).await;
            let mut rt = runtime(&base, FLASH);
            rt.no_tool_calls = true;
            assert_eq!(run(&[rt]).await.unwrap().0.content, "Here is what I found.");
            assert_eq!(messages(&log, 1).last().unwrap()["content"], WORDS_ONLY);
            // It does not listen: the caller has its own words for that.
            let (base, log) = server(move |_, _| says(call, "stop")).await;
            let mut rt = runtime(&base, FLASH);
            rt.no_tool_calls = true;
            assert_eq!((run(&[rt]).await.unwrap().0.content.as_str(), log.lock().unwrap().len()), ("", 2));
        }
    }

    #[tokio::test]
    async fn a_call_the_server_lost_is_asked_for_again() {
        let (base, log) = server(|i, _| if i == 0 { says("I write the file now.", "tool_calls") } else { calls("{}", "tool_calls") }).await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.tool_calls.len(), 1);
        assert_eq!(messages(&log, 1).last().unwrap()["content"], CALL_AGAIN);
        // It goes on like that: the words stand, as before.
        let (base, log) = server(|_, _| says("Done.", "tool_calls")).await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.content, "Done.");
        assert_eq!(log.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn thinking_without_a_reply_is_not_lost() {
        let (base, log) = server(|_, _| thinks(&format!("I will write it.\n{LEAK}"), "")).await;
        let (r, _) = run(&[runtime(&base, FLASH)]).await.unwrap();
        assert_eq!((r.tool_calls.len(), r.reasoning.as_str(), log.lock().unwrap().len()), (1, "I will write it.", 1));
        let (base, log) = server(|i, _| if i == 0 { thinks("Plan: grep first", "") } else { says("ok", "stop") }).await;
        run(&[runtime(&base, FLASH)]).await.unwrap();
        let sent = messages(&log, 1);
        assert_eq!(sent[sent.len() - 2]["reasoning_content"], "Plan: grep first");
        assert_eq!(sent[sent.len() - 1]["content"], ANSWER_AFTER_THINKING);
        // A server that takes no reply without words, and a model that does not get its thinking back.
        let (base, log) = server(|i, b| match i {
            0 => thinks("Plan", ""),
            _ if b["messages"].as_array().unwrap().iter().any(|m| m["reasoning_content"] == "Plan") => (400, r#"{"error":{"message":"Invalid assistant message: content or tool_calls must be set"}}"#.into()),
            _ => says("ok", "stop"),
        })
        .await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.content, "ok");
        assert_eq!(log.lock().unwrap().len(), 3);
        let (base, log) = server(|i, _| if i == 0 { thinks("Plan", "") } else { says("ok", "stop") }).await;
        run(&[runtime(&base, "m")]).await.unwrap();
        assert!(!messages(&log, 1).iter().any(|m| m["reasoning_content"] == "Plan"));
        // The rest of a cut answer is asked for with the thinking behind it.
        let (base, log) = server(|i, _| if i == 0 { (200, format!("data: {}\n\n", json!({"choices": [{"delta": {"reasoning_content": "Count.", "content": "One two"}}]}))) } else { says(" three.", "stop") }).await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.content, "One two three.");
        let sent = messages(&log, 1);
        assert_eq!(sent[sent.len() - 2], json!({"role": "assistant", "content": "One two", "reasoning_content": "Count."}));
    }

    #[tokio::test]
    async fn a_reply_the_server_broke_off_goes_on() {
        let (base, log) = server(|i, _| if i == 0 { says("One two", "insufficient_system_resource") } else { says(" three.", "stop") }).await;
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "One two three.");
        assert_eq!(log.lock().unwrap().len(), 2);
        // Twice in a row it still says when a reply is complete.
        let (base, _) = server(|i, _| match i {
            0 => says("One", "error"),
            1 => says(" two", "error"),
            _ => says(" three.", "stop"),
        })
        .await;
        let rt = runtime(&base, "m");
        assert_eq!(run(&[rt.clone()]).await.unwrap().0.content, "One two three.");
        assert!(!never_ends(&rt));
        // Nothing came: the server gets a moment.
        let (base, _) = server(|i, _| if i == 0 { says("", "insufficient_system_resource") } else { says("here", "stop") }).await;
        let t = Instant::now();
        assert_eq!(run(&[runtime(&base, "m")]).await.unwrap().0.content, "here");
        assert!(t.elapsed() >= Duration::from_millis(800));
    }

    /// The rest of an answer breaks off as well and is asked for once more: the
    /// first part stays on the screen meanwhile, and stands there once.
    #[tokio::test]
    async fn the_first_part_stays_when_the_rest_comes_again() {
        let (base, log) = server(|i, _| match i {
            0 => says("One two", "length"),
            1 => sse(&[json!({"choices": [{"delta": {"content": " thr"}}]}), json!({"error": {"type": "overloaded_error", "message": "Overloaded"}})]),
            _ => says(" three.", "stop"),
        })
        .await;
        let (r, shown, told) = watched(&[runtime(&base, "m")], &[]).await;
        assert_eq!((r.unwrap().0.content.as_str(), shown.as_str(), told.len(), log.lock().unwrap().len()), ("One two three.", "One two three.", 1, 3));
    }

    /// It never comes: the first part is the answer, with the reason. When the
    /// rest begins with a thought, that goes and the first part stays.
    #[tokio::test]
    async fn an_answer_without_its_rest_says_why() {
        const BROKE: &str = r#"{"error":{"message":"Insufficient Balance"}}"#;
        let (base, _) = server(|i, b| match (i, b["model"] == "poor") {
            (0, _) | (_, true) => (402, BROKE.into()),
            (1, _) => says("One two", "length"),
            _ => sse(&[json!({"choices": [{"delta": {"content": " three"}}]}), serde_json::from_str(BROKE).unwrap()]),
        })
        .await;
        let (r, shown, _) = watched(&[runtime(&base, "poor"), runtime(&base, "rich")], &[]).await;
        let (r, at) = r.unwrap();
        let e = r.broke_off.expect("the reason");
        assert_eq!((at, r.content.as_str(), shown.as_str(), e.kind, e.at), (1, "One two", "One two three", ErrorKind::Quota, 1));

        let (base, _) = server(|i, _| if i == 0 { says("One two, ", "length") } else { says("Go on.\n</think>\n\nthree.", "stop") }).await;
        let (r, shown, _) = watched(&[runtime(&base, "m")], &[]).await;
        let r = r.unwrap().0;
        assert_eq!((r.content.as_str(), shown.as_str(), r.broke_off.is_none()), ("One two, three.", "One two, three.", true));
    }

    #[tokio::test]
    async fn a_server_that_wants_the_reasoning_back_gets_it() {
        let strict = |_: usize, b: &Value| {
            let all = b["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").all(|m| m["reasoning_content"].is_string());
            if all { says("fine", "stop") } else { (400, r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API.","type":"invalid_request_error"}}"#.into()) }
        };
        // By its name at once, a model of another name after the first refusal.
        let (base, log) = server(strict).await;
        assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.content, "fine");
        assert_eq!(log.lock().unwrap().len(), 1);
        let rt = runtime(&base, "house-model");
        assert_eq!(run(&[rt.clone()]).await.unwrap().0.content, "fine");
        assert!(log.lock().unwrap().len() == 3 && takes_reasoning_back(&rt));
        run(&[rt]).await.unwrap();
        assert_eq!(log.lock().unwrap().len(), 4, "remembered");
    }

    /// The reply before had no reasoning: an empty one is sent, and where that
    /// counts as missing a blank.
    #[tokio::test]
    async fn a_server_that_wants_no_empty_reasoning_gets_a_blank() {
        for error in [
            r#"{"error":{"message":"The reasoning content in the thinking mode must be passed back to the API.","type":"invalid_request_error"}}"#,
            r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API.","type":"invalid_request_error"}}"#,
        ] {
            let (base, log) = server(move |_, b| {
                let all = b["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").all(|m| m["reasoning_content"].as_str().is_some_and(|r| !r.is_empty()));
                if all { says("fine", "stop") } else { (400, error.into()) }
            })
            .await;
            for requests in [2, 3] {
                assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap().0.content, "fine");
                assert_eq!(log.lock().unwrap().len(), requests, "remembered: {error}");
            }
            assert_eq!(messages(&log, 0)[2]["reasoning_content"], "", "the others get it empty, as before");
            // It wants something else: it is not asked for ever.
            let (base, log) = server(move |_, _| (400, error.into())).await;
            assert_eq!(run(&[runtime(&base, FLASH)]).await.unwrap_err().kind, ErrorKind::BadRequest);
            assert_eq!(log.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn a_refused_none_does_not_cost_the_chat_its_level() {
        let (base, log) = server(|_, b| if b["reasoning_effort"] == "none" { (400, r#"{"error":{"message":"reasoning_effort: unknown variant `none`, expected one of `low`, `high`, `max`"}}"#.into()) } else { says("ok", "stop") }).await;
        let mut chat = runtime(&base, FLASH);
        (chat.reasoning_effort, chat.preset_effort) = (Some("xhigh".into()), Some("xhigh".into()));
        run(&[crate::config::background_runtime(&chat, 1_000)]).await.unwrap();
        run(&[chat.clone()]).await.unwrap();
        run(&[crate::config::background_runtime(&chat, 1_000)]).await.unwrap();
        let sent: Vec<(Value, Value)> = log.lock().unwrap().iter().map(|b| (b["reasoning_effort"].clone(), b["thinking"]["type"].clone())).collect();
        assert_eq!(sent, [(json!("none"), json!("disabled")), (Value::Null, json!("disabled")), (json!("xhigh"), Value::Null), (Value::Null, json!("disabled"))]);
        assert_eq!(crate::providers::effort_levels(&chat), crate::effort::LEVELS, "nothing is missing in the menu");
        // A relay that keeps the reason to itself.
        let (base, log) = server(|_, b| if b["reasoning_effort"] == "none" { (400, r#"{"error":{"message":"bad response status code 400"}}"#.into()) } else { says("ok", "stop") }).await;
        run(&[crate::config::background_runtime(&runtime(&base, FLASH), 1_000)]).await.unwrap();
        let sent: Vec<(Value, Value)> = log.lock().unwrap().iter().map(|b| (b["reasoning_effort"].clone(), b["thinking"]["type"].clone())).collect();
        assert_eq!(sent, [(json!("none"), json!("disabled")), (Value::Null, json!("disabled"))]);
    }

    const NO_PARSER: &str = r#"{"object":"error","message":"\"auto\" tool choice requires --enable-auto-tool-choice and --tool-call-parser to be set"}"#;

    #[tokio::test]
    async fn one_odd_server_does_not_take_the_tools_away() {
        let (base, log) = server(|i, _| if i == 0 { (400, NO_PARSER.into()) } else { calls("{}", "tool_calls") }).await;
        let rt = runtime(&base, FLASH);
        assert_eq!(run(&[rt.clone()]).await.unwrap().0.tool_calls.len(), 1);
        assert!(log.lock().unwrap()[1].get("tools").is_some() && model_limits::refused(&rt).is_empty());
        // Another model is there: it gets the work, with its tools.
        let (base, log) = server(|_, b| if b["model"] == FLASH { (400, NO_PARSER.into()) } else { calls("{}", "tool_calls") }).await;
        let (r, at) = run(&[runtime(&base, FLASH), runtime(&base, "backup")]).await.unwrap();
        assert_eq!((r.tool_calls.len(), at), (1, 1));
        assert!(log.lock().unwrap().iter().all(|b| b.get("tools").is_some()));
        // It goes on, and there is no other: better words than nothing.
        let (base, log) = server(|_, b| if b.get("tools").is_some() { (400, NO_PARSER.into()) } else { says("hello", "stop") }).await;
        let rt = runtime(&base, FLASH);
        assert_eq!(run(&[rt.clone()]).await.unwrap().0.content, "hello");
        assert_eq!(log.lock().unwrap().len(), 4);
        // The next turn says so again.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let http = reqwest::Client::new();
        let mut call = Call { http: &http, persistent: false, others: false, system_prompt: "", messages: &[], tools: &[json!({})], held: &[], signs: false, begins: Begins::Turn, chunk_tx: &tx };
        say_what_is_left_out(&call, &rt, &[json!({"role": "user", "content": "hi"})]);
        assert!(matches!(rx.try_recv(), Ok(StreamChunk::Notice(_))));
        // Once in a turn is enough, also when a file comes in the middle of it.
        for begins in [Begins::Nothing, Begins::File] {
            call.begins = begins;
            for later in [json!({"role": "tool", "content": "r"}), json!({"role": "user", "content": "[PUNI] note"}), json!({"role": "user", "content": "còn cái này"})] {
                say_what_is_left_out(&call, &rt, &[json!({"role": "user", "content": "hi"}), later]);
            }
        }
        assert!(rx.try_recv().is_err());
    }

    /// The turn before may have ended with a note it kept, not with words: that a
    /// new picture is left out is said all the same.
    #[tokio::test]
    async fn a_picture_left_out_is_told_however_the_last_turn_ended() {
        let (base, log) = server(|_, _| says("Mình không thấy ảnh.", "stop")).await;
        let rt = runtime(&base, "no-pictures");
        model_limits::learn_refused(&rt, "images");
        let picture = json!({ "role": "user", "content": [{ "type": "text", "text": "xem ảnh này" }, { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }] });
        let before = json!({ "role": "user", "content": "nhớ là tôi thích cà phê đen" });
        let kept = json!({ "role": "assistant", "content": "Đã nhớ.", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "memory", "arguments": "{}" } }] });
        let result = json!({ "role": "tool", "tool_call_id": "c1", "name": "memory", "content": "saved" });
        let note = json!({ "role": "user", "content": "[PUNI] Plan mode is on." });
        let words = json!({ "role": "user", "content": "chào" });
        for (messages, begins, told) in [
            (vec![before.clone(), kept.clone(), result.clone(), picture.clone()], Begins::Turn, 1),
            (vec![before.clone(), json!({ "role": "assistant", "content": "Đã nhớ." }), picture.clone(), note.clone()], Begins::Turn, 1),
            // One of an earlier turn is no news, and in the middle of a turn nothing begins.
            (vec![picture.clone(), json!({ "role": "assistant", "content": "Mình không thấy ảnh." }), words.clone()], Begins::Turn, 0),
            (vec![before.clone(), kept.clone(), result.clone(), picture.clone()], Begins::Nothing, 0),
            // But for one that has come right then, behind an answer or a step; not
            // for a file that is no picture.
            (vec![before.clone(), json!({ "role": "assistant", "content": "Đã nhớ." }), picture.clone()], Begins::File, 1),
            (vec![before.clone(), kept.clone(), result.clone(), picture.clone()], Begins::File, 1),
            (vec![picture.clone(), json!({ "role": "assistant", "content": "Mình không thấy ảnh." }), words.clone()], Begins::File, 0),
        ] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (_keep, cancel) = watch::channel(false);
            call_for_turn(&reqwest::Client::new(), &ModelHealth::default(), std::slice::from_ref(&rt), "auto", "s", &messages, &[], &[], false, begins, tx, cancel).await.unwrap();
            let mut notices = 0;
            while let Some(c) = rx.recv().await {
                notices += matches!(c, StreamChunk::Notice(_)) as usize;
            }
            assert_eq!(notices, told, "{messages:?}");
            assert!(!log.lock().unwrap().last().unwrap().to_string().contains("image_url"));
        }
    }

    #[tokio::test]
    async fn a_smaller_window_is_learned_from_too_much_output() {
        let (base, log) = server(|_, b| if b["max_tokens"].as_u64() > Some(700) { (400, r#"{"error":{"message":"This model's maximum context length is 262144 tokens. However, you requested 262444 tokens (261400 in the messages, 1044 in the completion)."}}"#.into()) } else { says("ok", "stop") }).await;
        let mut rt = runtime(&base, FLASH);
        rt.max_tokens = 256_000;
        // Too little room is an overflow, not a matter of output.
        assert_eq!(run(&[rt.clone()]).await.unwrap_err().kind, ErrorKind::Overflow);
        assert_eq!(log.lock().unwrap().len(), 1);
        let (base, _) = server(|_, b| if b["max_tokens"].as_u64() > Some(252_144) { (400, r#"{"error":{"message":"This model's maximum context length is 262144 tokens. However, you requested 266000 tokens (10000 in the messages, 256000 in the completion)."}}"#.into()) } else { says("ok", "stop") }).await;
        let mut rt = runtime(&base, FLASH);
        rt.max_tokens = 256_000;
        run(&[rt.clone()]).await.unwrap();
        model_limits::refresh(&mut rt);
        assert_eq!(rt.context_window_tokens, 262_144);
    }
}
