//! What a model can take and give: its context window, the most output tokens
//! it may write, and request fields it refuses.
//!
//! Nobody should have to type these numbers. They come, in this order, from
//! the user's settings, from what the provider said (an error text that names
//! the limit, a local server's own settings), from the provider's model list,
//! from a table of known models, and else from careful defaults. A wrong guess
//! costs one refused request: the error corrects it and is remembered
//! (`<data>/cache/model_limits.json`).
//!
//! Local servers are asked directly: Ollama cuts a prompt that is longer than
//! its `num_ctx` without a word, and the model then works without its
//! instructions.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use crate::config::ResolvedModelRuntime;

const DEFAULT_WINDOW: u32 = 128_000;
const DEFAULT_OUTPUT: u32 = 16_384;
/// Gemini's web app takes less than the API; how much depends on the account,
/// and it does not say. Earlier versions of PUNI counted on this much.
const GEMINI_WEB_WINDOW: u32 = 128_000;

const M: u32 = 1_000_000;
const MI: u32 = 1_048_576;

/// Model names (a part of the name, `.` written as `-`), context window, most
/// output tokens (0: not known). The longest name that fits wins.
#[rustfmt::skip]
const TABLE: &[(&str, u32, u32)] = &[
    // Anthropic
    ("claude-fable", M, 128_000), ("claude-mythos", M, 128_000),
    ("claude-opus-5", M, 128_000), ("claude-sonnet-5", M, 128_000), ("claude-haiku-5", M, 128_000),
    ("claude-opus-4-8", M, 128_000), ("claude-opus-4-7", M, 128_000), ("claude-opus-4-6", M, 128_000), ("claude-sonnet-4-6", M, 128_000),
    ("claude-opus-4-5", 200_000, 64_000), ("claude-sonnet-4-5", 200_000, 64_000), ("claude-haiku-4-5", 200_000, 64_000),
    ("claude-sonnet-4", 200_000, 64_000), ("claude-opus-4", 200_000, 32_000),
    ("claude-3-7", 200_000, 64_000), ("claude-3-5", 200_000, 8_192), ("claude-3", 200_000, 4_096), ("claude", 200_000, 32_000),
    // OpenAI
    ("gpt-6", 1_050_000, 128_000), ("gpt-5-6", 1_050_000, 128_000), ("gpt-5-5", 1_050_000, 128_000), ("gpt-5-4", 1_050_000, 128_000),
    ("gpt-5-4-mini", 400_000, 128_000), ("gpt-5-4-nano", 400_000, 128_000), ("gpt-5-3-codex-spark", 128_000, 32_000),
    ("gpt-5-chat", 128_000, 16_384), ("gpt-5-1-chat", 128_000, 16_384), ("gpt-5-2-chat", 128_000, 16_384), ("gpt-5", 400_000, 128_000),
    ("gpt-4-1", 1_047_576, 32_768), ("gpt-4-5", 128_000, 16_384), ("gpt-4o", 128_000, 16_384), ("gpt-4-turbo", 128_000, 4_096), ("gpt-4-1106", 128_000, 4_096), ("gpt-4-0125", 128_000, 4_096), ("gpt-4-32k", 32_768, 4_096), ("gpt-4", 8_192, 4_096),
    ("gpt-3-5", 16_385, 4_096), ("gpt-oss", 131_072, 32_768), ("chatgpt-4o", 128_000, 16_384),
    ("o1", 200_000, 100_000), ("o1-mini", 128_000, 65_536), ("o1-preview", 128_000, 32_768), ("o3", 200_000, 100_000), ("o4-mini", 200_000, 100_000),
    // Google
    ("gemini", MI, 65_536), ("gemini-2-0", MI, 8_192), ("gemini-1-5", MI, 8_192),
    ("gemma-4", 262_144, 0), ("gemma4", 262_144, 0), ("gemma-3", 131_072, 8_192), ("gemma3", 131_072, 8_192), ("gemma", 8_192, 0),
    // DeepSeek
    ("deepseek-v4", M, 384_000), ("deepseek-v4-1", M, 384_000), ("deepseek-flash", M, 384_000), ("deepseek-chat", M, 64_000), ("deepseek-reasoner", M, 64_000), ("deepseek-r1", 131_072, 32_768), ("deepseek", 131_072, 32_768),
    // Qwen
    ("qwen4", M, 65_536), ("qwen3-8", 262_144, 65_536), ("qwen3-7", 262_144, 65_536), ("qwen3-6", 262_144, 65_536), ("qwen3-5", 262_144, 65_536),
    ("qwen3-8-max", M, 65_536), ("qwen3-8-plus", M, 65_536), ("qwen3-8-flash", M, 65_536), ("qwen3-7-max", M, 65_536), ("qwen3-7-plus", M, 65_536), ("qwen3-7-flash", M, 65_536),
    ("qwen3-6-max", M, 65_536), ("qwen3-6-plus", M, 65_536), ("qwen3-6-flash", M, 65_536), ("qwen3-5-plus", M, 65_536), ("qwen3-5-flash", M, 65_536),
    ("qwen3-coder-plus", M, 65_536), ("qwen3-coder-flash", M, 65_536), ("qwen3-coder", 262_144, 65_536), ("qwen3-max", 262_144, 65_536), ("qwen3", 131_072, 32_768),
    ("qwen2-5", 131_072, 8_192), ("qwen-plus", M, 32_768), ("qwen-flash", M, 32_768), ("qwen-turbo", M, 16_384), ("qwen-long", M, 8_192), ("qwen-max", 131_072, 8_192), ("qwq", 131_072, 32_768), ("qwen", 131_072, 0),
    // Z.AI, Moonshot, MiniMax, Xiaomi, StepFun, Tencent
    ("glm-5-2", M, 131_072), ("glm-5-3", M, 131_072), ("glm-5", 202_752, 131_072), ("glm-4-7", 202_752, 65_536), ("glm-4-6", 202_752, 65_536), ("glm-4-6v", 131_072, 32_768), ("glm-4-5", 131_072, 65_536), ("glm", 131_072, 0),
    ("kimi-k3", MI, 131_072), ("kimi", 262_144, 32_768), ("moonshot-v1", 131_072, 8_192), ("moonshot-v1-32k", 32_768, 8_192), ("moonshot-v1-8k", 8_192, 4_096),
    ("minimax-m4", M, 131_072), ("minimax-m3", M, 131_072), ("minimax", 204_800, 65_536),
    ("mimo", MI, 65_536), ("mimo-v2-flash", 262_144, 65_536), ("mimo-v2-omni", 262_144, 65_536), ("step-3", 262_144, 0), ("hunyuan", 262_144, 0), ("hy3", 262_144, 0), ("ernie-5", 131_072, 0), ("doubao-seed", 262_144, 32_768), ("seed-oss", 524_288, 0),
    // xAI
    ("grok-4-fast", 2 * M, 30_000), ("grok-4-1-fast", 2 * M, 30_000), ("grok-4-20", M, 0), ("grok-4-3", M, 0), ("grok-4-5", 500_000, 128_000), ("grok-4-6", 500_000, 128_000), ("grok-4-7", 500_000, 128_000), ("grok-4", 256_000, 0), ("grok-code", 256_000, 10_000), ("grok", 131_072, 0),
    // Mistral, Meta, Cohere, Microsoft, NVIDIA, Amazon, others
    ("mistral-large-3", 262_144, 0), ("mistral-medium", 131_072, 0), ("mistral-large", 131_072, 0), ("mistral-small", 131_072, 0), ("codestral", 262_144, 0), ("devstral", 262_144, 0), ("magistral", 131_072, 40_000), ("ministral", 131_072, 0), ("mixtral", 32_768, 0), ("mistral", 32_768, 0),
    ("llama-4", MI, 8_192), ("llama-3", 131_072, 8_192), ("llama3-1", 131_072, 8_192), ("llama3-2", 131_072, 8_192), ("llama3-3", 131_072, 8_192), ("llama3", 8_192, 4_096), ("llama", 131_072, 0),
    ("command-a", 262_144, 8_000), ("command-r", 131_072, 4_000), ("phi-4", 16_384, 0), ("phi4", 16_384, 0), ("nemotron-3", M, 0), ("nemotron", 131_072, 0),
    ("nova-micro", 131_072, 10_000), ("nova", 300_000, 10_000), ("jamba", 262_144, 4_096), ("sonar", 131_072, 8_000), ("solar", 65_536, 0), ("granite", 131_072, 0),
];

/// Lower case, the part behind the last `/`, no `:tag`, dots as dashes.
fn plain(model: &str) -> String {
    let m = model.trim().to_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    m.split(':').next().unwrap_or(m).replace(['.', '_', '@'], "-")
}

/// Context window and most output tokens of a model known by name.
pub fn known(model: &str) -> Option<(u32, u32)> {
    let m = plain(model);
    let fits = |key: &str| {
        m.match_indices(key).any(|(i, _)| {
            let before = m[..i].chars().next_back();
            let after = m[i + key.len()..].chars().next();
            before.is_none_or(|c| !c.is_ascii_alphanumeric()) && after.is_none_or(|c| !c.is_ascii_alphanumeric())
        })
    };
    TABLE.iter().filter(|(k, _, _)| fits(k)).max_by_key(|(k, _, _)| k.len()).map(|(_, w, o)| (*w, *o))
}

// ---------------------------------------------------------------- what was learned

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
struct Entry {
    /// From an error text or a local server.
    window: u32,
    output: u32,
    learned_ms: i64,
    /// From the provider's model list.
    listed_window: u32,
    listed_output: u32,
    listed_ms: i64,
    /// Request fields the model refused.
    refused: BTreeSet<String>,
    refused_ms: i64,
    /// Pictures of this weight (bytes) were too heavy for the server, and when.
    heavy: u64,
    heavy_ms: i64,
    /// It says why its answers end: see [`says_why`].
    says_why: bool,
    /// Tools, pictures or a thinking level were refused, and when. Relays send
    /// one model to several servers, and one of them may be set up wrongly: this
    /// is kept in memory only and forgotten after an hour.
    #[serde(skip)]
    briefly: BTreeMap<String, i64>,
    /// The thinking level that was found instead of a refused one.
    #[serde(skip)]
    instead: BTreeMap<String, String>,
    /// Output that worked after more was refused without a word why, and when.
    /// In memory and for an hour as well: it may have been something else.
    #[serde(skip)]
    guess: (u32, i64),
    /// A server of the user's own: kept in memory only.
    #[serde(skip)]
    local: bool,
}

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
/// What a model can hardly do without, and what the user chose: see
/// [`Entry::briefly`]. `effort:<level>` is one thinking level.
fn is_brief(field: &str) -> bool {
    matches!(field, "tools" | "images" | "reasoning_effort" | "reasoning") || field.starts_with("effort:")
}

impl Entry {
    /// Limits change (plans, server settings): what is old is asked again.
    fn fresh(mut self, now: i64) -> Self {
        if now - self.learned_ms > DAY_MS {
            (self.window, self.output) = (0, 0);
        }
        if now - self.listed_ms > 14 * DAY_MS {
            (self.listed_window, self.listed_output) = (0, 0);
        }
        if now - self.refused_ms > 14 * DAY_MS {
            self.refused.clear();
        }
        if now - self.heavy_ms > DAY_MS {
            self.heavy = 0;
        }
        // Earlier versions wrote these down for two weeks.
        self.refused.retain(|f| !is_brief(f));
        self.briefly.retain(|_, at| now - *at <= HOUR_MS);
        if now - self.guess.1 > HOUR_MS {
            self.guess = (0, 0);
        }
        self
    }
}

static STORE: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

fn file() -> std::path::PathBuf {
    crate::config::data_dir().join("cache").join("model_limits.json")
}

fn host(base: &str) -> &str {
    let h = base.split("://").nth(1).unwrap_or(base);
    h.split(['/', '?']).next().unwrap_or(h)
}

/// A server on this PC or in the home network.
pub fn is_local(rt: &ResolvedModelRuntime) -> bool {
    local_server(&rt.api_base)
}

fn local_server(base: &str) -> bool {
    let h = host(base);
    let name = h.trim_start_matches('[').split([']', ':']).next().unwrap_or(h);
    let private = name.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
        std::net::IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(),
        std::net::IpAddr::V6(v) => v.is_loopback(),
    });
    private || h.starts_with("[::1]") || name.eq_ignore_ascii_case("localhost") || name.to_lowercase().ends_with(".local")
}

fn key(model: &str, base: &str) -> String {
    format!("{}@{}", model.trim().to_lowercase(), host(base))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn with_store<R>(f: impl FnOnce(&mut HashMap<String, Entry>) -> R) -> R {
    let mut g = STORE.lock().unwrap_or_else(|p| p.into_inner());
    let map = g.get_or_insert_with(|| std::fs::read_to_string(file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default());
    f(map)
}

fn entry(rt: &ResolvedModelRuntime) -> Entry {
    with_store(|m| m.get(&key(&rt.model, &rt.api_base)).cloned()).unwrap_or_default().fresh(now())
}

/// Changes what is known about one model and writes it down unless `quiet`.
/// Local servers are never written to disk: their limits are settings of a
/// program that can change any minute.
fn change(model: &str, base: &str, quiet: bool, f: impl FnOnce(&mut Entry)) {
    let quiet = quiet || local_server(base);
    let text = with_store(|m| {
        let e = m.entry(key(model, base)).or_default();
        let before = e.clone();
        // What has had its day goes first: a new limit sets the time for both,
        // and an old one beside it would count again. (What was refused weeks
        // ago is sent again, and may be refused again.)
        *e = std::mem::take(e).fresh(now());
        f(e);
        e.local = local_server(base);
        if *e == before || quiet {
            return None;
        }
        let keep: HashMap<&String, &Entry> = m.iter().filter(|(_, e)| !e.local).collect();
        serde_json::to_string_pretty(&keep).ok()
    });
    if let Some(t) = text {
        let path = file();
        let tmp = path.with_extension("tmp");
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(&path));
        if std::fs::write(&tmp, t).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// The provider named the context window.
pub fn learn_window(rt: &ResolvedModelRuntime, tokens: u64) {
    let tokens = tokens.min(u32::MAX as u64) as u32;
    change(&rt.model, &rt.api_base, false, |e| {
        e.window = tokens;
        e.learned_ms = now();
    });
}

/// The provider named the most output tokens.
pub fn learn_output(rt: &ResolvedModelRuntime, tokens: u64) {
    let tokens = tokens.min(u32::MAX as u64) as u32;
    change(&rt.model, &rt.api_base, false, |e| {
        e.output = tokens;
        e.learned_ms = now();
    });
}

/// The server refused a request with pictures of this weight.
pub fn learn_heavy(rt: &ResolvedModelRuntime, bytes: u64) {
    let less = Some(entry(rt).heavy).filter(|h| *h > 0).map_or(bytes, |h| h.min(bytes));
    change(&rt.model, &rt.api_base, false, |e| {
        e.heavy = less;
        e.heavy_ms = now();
    });
}

/// Less than this is sent to it in pictures; 0: nothing was refused lately.
pub fn heavy(rt: &ResolvedModelRuntime) -> u64 {
    entry(rt).heavy
}

/// This much output worked where more was refused without a word why.
pub fn guess_output(rt: &ResolvedModelRuntime, tokens: u32) {
    change(&rt.model, &rt.api_base, true, |e| e.guess = (tokens, now()));
}

/// The server does not take this thinking level; `instead` is what was found
/// for it. Kept for an hour, and only for this level.
pub fn learn_level(rt: &ResolvedModelRuntime, level: &str, instead: Option<&str>) {
    learn_refused(rt, &format!("effort:{level}"));
    change(&rt.model, &rt.api_base, true, |e| {
        match instead {
            Some(i) => e.instead.insert(level.to_string(), i.to_string()),
            None => e.instead.remove(level),
        };
    });
}

/// `None`: this thinking level was not refused lately. Else what was found
/// instead, when something was.
pub fn instead_of_level(rt: &ResolvedModelRuntime, level: &str) -> Option<Option<String>> {
    let (e, level) = (entry(rt), level.to_lowercase());
    e.briefly.contains_key(&format!("effort:{level}")).then(|| e.instead.get(&level).cloned())
}

/// The model or the server refused a request field (see
/// [`crate::model_errors::refused_field`]). Returns false when that was known,
/// so a field is dropped once and not for ever. Tools, pictures and thinking
/// levels are kept for an hour and never written down.
pub fn learn_refused(rt: &ResolvedModelRuntime, field: &str) -> bool {
    let mut fresh = false;
    if is_brief(field) {
        change(&rt.model, &rt.api_base, true, |e| fresh = e.briefly.insert(field.to_string(), now()).is_none_or(|at| now() - at > HOUR_MS));
        return fresh;
    }
    change(&rt.model, &rt.api_base, false, |e| {
        fresh = e.refused.insert(field.to_string());
        e.refused_ms = now();
    });
    fresh
}

/// The model took after all what it had refused.
pub fn forget_refused(rt: &ResolvedModelRuntime, field: &str) {
    if refused(rt).contains(field) {
        change(&rt.model, &rt.api_base, is_brief(field), |e| {
            e.refused.remove(field);
            e.briefly.remove(field);
        });
    }
}

pub fn refused(rt: &ResolvedModelRuntime) -> BTreeSet<String> {
    let e = entry(rt);
    e.refused.into_iter().chain(e.briefly.into_keys()).collect()
}

/// Whether the server has said before why an answer of this model ended
/// (`finish_reason`). One that comes without a reason was cut off then: relays
/// close a stream in order also when their own server broke off in the middle.
pub fn says_why(rt: &ResolvedModelRuntime) -> bool {
    entry(rt).says_why
}

/// It gave a reason, or it has stopped giving any.
pub fn learn_says_why(rt: &ResolvedModelRuntime, yes: bool) {
    if says_why(rt) != yes {
        change(&rt.model, &rt.api_base, false, |e| e.says_why = yes);
    }
}

/// Whether a model is known to call tools: a server that says otherwise is set
/// up wrongly or was the wrong one.
pub fn surely_takes_tools(model: &str) -> bool {
    const NAMES: [&str; 20] = [
        "deepseek-v3", "deepseek-v4", "deepseek-flash", "gpt-4", "gpt-5", "gpt-6", "claude", "gemini-2", "gemini-3", "qwen3", "qwen4", "glm-4", "glm-5", "kimi-k2", "kimi-k3", "minimax-m", "grok-4", "mistral-large", "devstral", "gpt-oss",
    ];
    let m = plain(model);
    NAMES.iter().any(|n| m.contains(n))
}

// ---------------------------------------------------------------- the limits of a call

/// Sets the limits of a runtime that has just been made from the config.
pub fn apply(rt: &mut ResolvedModelRuntime) {
    rt.window_auto = rt.context_window_tokens == 0;
    rt.output_auto = rt.max_tokens == 0;
    refresh(rt);
}

/// Sets them again after something was learned.
pub fn refresh(rt: &mut ResolvedModelRuntime) {
    let e = entry(rt);
    let table = known(&crate::bedrock::known_as(rt));
    let mut window = [e.window, e.listed_window, table.map_or(0, |t| t.0)].into_iter().find(|w| *w > 0).unwrap_or(DEFAULT_WINDOW);
    if rt.backend == "openai_codex" && e.window == 0 {
        // The ChatGPT sign-in allows less than the API does.
        window = window.min(272_000);
    }
    if rt.backend == "gemini_web" && e.window == 0 {
        window = window.min(GEMINI_WEB_WINDOW);
    }
    if rt.window_auto {
        rt.context_window_tokens = window;
    } else if e.window > 0 {
        rt.context_window_tokens = rt.context_window_tokens.min(e.window);
    }
    // A list that gives the window as the most output says nothing about output.
    let listed = if e.listed_output < e.listed_window { e.listed_output } else { 0 };
    let most = [e.output, listed, table.map_or(0, |t| t.1)].into_iter().find(|o| *o > 0);
    if rt.output_auto {
        rt.max_tokens = auto_output(rt, most);
    } else if e.output > 0 {
        rt.max_tokens = rt.max_tokens.min(e.output);
    }
    if e.guess.0 > 0 && rt.max_tokens > 0 {
        rt.max_tokens = rt.max_tokens.min(e.guess.0);
    }
}

/// How much output to ask for when the user has not said: room for thinking
/// and a long file, without asking for what only raises the price limit check
/// of some providers. 0 leaves the field out: local servers then write until
/// they are done.
fn auto_output(rt: &ResolvedModelRuntime, most: Option<u32>) -> u32 {
    if rt.api != "anthropic_messages" && is_local(rt) {
        return 0;
    }
    let thinks_long = matches!(rt.reasoning_effort.as_deref().map(str::to_lowercase).as_deref(), Some("high" | "xhigh" | "max"));
    let claude = plain(&crate::bedrock::known_as(rt)).contains("claude");
    let quiet = rt.reasoning_effort.as_deref().is_some_and(|e| e.eq_ignore_ascii_case("none"));
    let want = if crate::providers::is_deepseek_v4(&rt.model) && !quiet {
        // Its thinking counts as output and can take most of 64,000: DeepSeek
        // itself asks for this much.
        256_000
    } else if thinks_long || claude {
        64_000
    } else {
        32_000
    };
    let cap = most.unwrap_or(DEFAULT_OUTPUT);
    want.min(cap).min((rt.context_window_tokens / 2).max(1_024))
}

/// A larger output for one more try of a reply that was cut off, or `None`
/// when the model is at its limit already.
pub fn larger_output(rt: &ResolvedModelRuntime) -> Option<u32> {
    if rt.max_tokens == 0 {
        return None;
    }
    let e = entry(rt);
    // A small guess may be far too low: up to what most servers allow is tried.
    let guess = if e.guess.0 > 0 { e.guess.0.saturating_mul(4).min(64_000).max(e.guess.0) } else { 0 };
    let most = [guess, e.output, e.listed_output, known(&crate::bedrock::known_as(rt)).map_or(0, |t| t.1)].into_iter().find(|o| *o > 0).unwrap_or(32_000);
    let next = rt.max_tokens.saturating_mul(4).max(32_000).min(most).min(rt.context_window_tokens / 2);
    (next > rt.max_tokens + rt.max_tokens / 4).then_some(next)
}

// ---------------------------------------------------------------- model lists

/// Window and output limit in one item of a `/models` answer.
fn listed_limits(item: &Value) -> (u32, u32) {
    const PLACES: &[&str] = &["", "/top_provider", "/metadata", "/capabilities/limits", "/limits", "/meta", "/model_info"];
    let pick = |names: &[&str]| {
        PLACES.iter().find_map(|p| {
            let o = if p.is_empty() { item } else { item.pointer(p)? };
            names.iter().find_map(|n| o.get(n).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).filter(|n| (1_024..=10_000_000).contains(n)))
        })
    };
    let window = pick(&[
        "loaded_context_length", "n_ctx", "max_model_len", "context_length", "context_window", "context_size", "max_context_length", "max_context_window_tokens", "max_input_tokens", "inputTokenLimit", "max_position_embeddings",
        "max_sequence_length", "max_seq_len", "ctx_size", "contextLength",
    ]);
    let output = pick(&["max_completion_tokens", "max_output_tokens", "outputTokenLimit", "maxOutputTokens"]).or_else(|| window.and_then(|_| pick(&["max_tokens"])));
    (window.unwrap_or(0) as u32, output.unwrap_or(0) as u32)
}

fn items(v: &Value) -> impl Iterator<Item = (&str, &Value)> {
    v.get("data").or_else(|| v.get("models")).unwrap_or(v).as_array().into_iter().flatten().filter_map(|m| {
        let id = m.get("id").or_else(|| m.get("name")).or_else(|| m.get("model")).and_then(Value::as_str)?;
        Some((id.strip_prefix("models/").unwrap_or(id), m))
    })
}

/// Remembers the limits a provider's `/models` answer gives.
pub fn note_listing(rt: &ResolvedModelRuntime, answer: &Value) {
    let found: Vec<(String, u32, u32)> = items(answer)
        .filter_map(|(id, m)| {
            let (w, o) = listed_limits(m);
            (w > 0 || o > 0).then(|| (id.to_string(), w, o))
        })
        .collect();
    // All but the last quietly, so that the file is written once.
    let n = found.len();
    for (i, (id, w, o)) in found.into_iter().enumerate() {
        change(&id, &rt.api_base, i + 1 < n, |e| {
            (e.listed_window, e.listed_output, e.listed_ms) = (w, o, now());
        });
    }
}

static ASKED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Asks the provider for its model list in the background, once per run, when
/// nothing is known about this model.
pub fn learn_in_background(http: &reqwest::Client, rt: &ResolvedModelRuntime) {
    let e = entry(rt);
    if !rt.window_auto || is_local(rt) || e.listed_window > 0 || e.window > 0 || known(&rt.model).is_some() || !crate::model_list::can_list(&rt.provider_name) {
        return;
    }
    if !ASKED.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).insert(host(&rt.api_base).to_string()) {
        return;
    }
    let (http, rt) = (http.clone(), rt.clone());
    tokio::spawn(async move {
        if let Ok(v) = crate::model_list::fetch(&http, &rt).await {
            note_listing(&rt, &v);
        }
    });
}

// ---------------------------------------------------------------- local servers

static PROBED: Mutex<Option<HashMap<String, std::time::Instant>>> = Mutex::new(None);

async fn get_json(http: &reqwest::Client, url: &str, body: Option<Value>) -> Option<Value> {
    let req = match body {
        Some(b) => http.post(url).json(&b),
        None => http.get(url),
    };
    let r = req.timeout(Duration::from_secs(2)).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json().await.ok()
}

/// What Ollama's `/api/show` says: `num_ctx` set for the model, and the most the model can do.
fn ollama_show(v: &Value) -> (Option<u64>, Option<u64>) {
    let set = v.get("parameters").and_then(Value::as_str).and_then(|p| p.lines().find_map(|l| l.trim().strip_prefix("num_ctx").and_then(|n| n.trim().parse().ok())));
    let most = v.get("model_info").and_then(Value::as_object).and_then(|o| o.iter().find(|(k, _)| k.ends_with(".context_length")).and_then(|(_, v)| v.as_u64()));
    (set, most)
}

/// A server of a kind that can be asked: one of the known local providers, or
/// something on the port one of them uses.
fn answers_probes(rt: &ResolvedModelRuntime) -> bool {
    let port = host(&rt.api_base).rsplit(':').next().and_then(|p| p.parse::<u16>().ok()).unwrap_or(0);
    is_local(rt) && (crate::registry::find_provider_spec(&rt.provider_name).is_some_and(|s| s.is_local) || matches!(port, 11434 | 1234 | 1337 | 8000 | 8080))
}

/// Asks a local server how much context it really keeps. Cached for a minute.
pub async fn probe_local(http: &reqwest::Client, rt: &ResolvedModelRuntime) {
    if !answers_probes(rt) || rt.model.is_empty() {
        return;
    }
    let k = key(&rt.model, &rt.api_base);
    {
        let mut g = PROBED.lock().unwrap_or_else(|p| p.into_inner());
        let map = g.get_or_insert_with(HashMap::new);
        if map.get(&k).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        map.insert(k, std::time::Instant::now());
    }
    let root = rt.api_base.trim_end_matches('/').trim_end_matches("/v1").trim_end_matches("/api").to_string();
    let same = |id: &str| id.eq_ignore_ascii_case(&rt.model) || id.strip_suffix(":latest").is_some_and(|s| s.eq_ignore_ascii_case(&rt.model));
    let in_list = |v: &Value| items(v).find(|(id, _)| same(id)).map(|(_, m)| listed_limits(m).0 as u64).filter(|n| *n > 0);

    let found: Option<u64> = async {
        if let Some(v) = get_json(http, &format!("{root}/api/ps"), None).await {
            // Ollama: a loaded model says what it was loaded with.
            if let Some(n) = in_list(&v) {
                return Some(n);
            }
            let (set, _) = ollama_show(&get_json(http, &format!("{root}/api/show"), Some(json!({ "model": rt.model }))).await?);
            return set;
        }
        if let Some(n) = get_json(http, &format!("{root}/api/v0/models"), None).await.and_then(|v| in_list(&v)) {
            return Some(n); // LM Studio
        }
        if let Some(v) = get_json(http, &format!("{root}/props"), None).await {
            // llama.cpp
            if let Some(n) = v.pointer("/default_generation_settings/n_ctx").or_else(|| v.get("n_ctx")).and_then(Value::as_u64) {
                return Some(n);
            }
        }
        get_json(http, &format!("{}/models", rt.api_base.trim_end_matches('/')), None).await.and_then(|v| in_list(&v)) // vLLM and others
    }
    .await;
    if let Some(n) = found.filter(|n| *n >= 512) {
        learn_window(rt, n);
    }
}

/// Compares what was sent with what the server says it read. A local server
/// that read far less has cut the prompt: the window is learned, and the
/// returned text tells the user what to change. Once per model and run.
pub fn cut_by_server(rt: &ResolvedModelRuntime, estimated: usize, reported: i64) -> Option<String> {
    if !is_local(rt) || reported < 256 || estimated < 3_000 || (reported as usize) * 10 > estimated * 6 {
        return None;
    }
    learn_window(rt, reported as u64);
    let k = format!("cut:{}", key(&rt.model, &rt.api_base));
    if !ASKED.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).insert(k) {
        return None;
    }
    Some(if crate::island::ui_vi() {
        format!("Máy chủ model chỉ đọc khoảng {reported} token và bỏ phần đầu của cuộc trò chuyện, nên model thiếu chỉ dẫn. Tăng độ dài ngữ cảnh của máy chủ lên ít nhất 32768 (Ollama: biến môi trường OLLAMA_CONTEXT_LENGTH).")
    } else {
        format!("The model server read only about {reported} tokens and dropped the beginning, so the model lacks its instructions. Raise the server's context length to at least 32768 (Ollama: the environment variable OLLAMA_CONTEXT_LENGTH).")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(model: &str, base: &str, effort: Option<&str>) -> ResolvedModelRuntime {
        let mut c = crate::config::Config::default();
        c.agents.defaults.provider = "box".into();
        c.agents.defaults.model = model.into();
        c.agents.defaults.reasoning_effort = effort.map(Into::into);
        c.providers.insert("box".into(), crate::config::ProviderConfig { api_key: Some("k".into()), api_base: Some(base.into()), ..Default::default() });
        crate::config::resolve_model_runtime(&c, None)
    }

    #[test]
    fn names_are_recognised() {
        for (name, w, o) in [
            ("claude-opus-5-5", M, 128_000),
            ("us.anthropic.claude-opus-4-6-v1:0", M, 128_000),
            ("anthropic/claude-sonnet-4.5", 200_000, 64_000),
            ("claude-sonnet-4-20250514", 200_000, 64_000),
            ("claude-opus-4@20250514", 200_000, 32_000),
            ("gpt-5.4-mini-2026-03-01", 400_000, 128_000),
            ("gpt-5.1-codex", 400_000, 128_000),
            ("openai/gpt-oss-120b:free", 131_072, 32_768),
            ("o3-mini", 200_000, 100_000),
            ("gemini-2.5-pro", MI, 65_536),
            ("qwen3:8b", 131_072, 32_768),
            ("qwen/qwen3-8b", 131_072, 32_768),
            ("qwen3.8-max", M, 65_536),
            ("moonshotai/kimi-k2.5", 262_144, 32_768),
            ("accounts/fireworks/models/llama-v3p3-70b-instruct", 131_072, 0),
            ("deepseek-v4-flash", M, 384_000),
            ("glm-4.6v", 131_072, 32_768),
        ] {
            assert_eq!(known(name), Some((w, o)), "{name}");
        }
        assert_eq!(known("fake-model"), None);
        assert_eq!(known("foo3"), None);
        assert_eq!(known(""), None);
    }

    #[test]
    fn limits_come_from_the_best_source() {
        // Not chosen by the user: the table decides; output leaves room for thinking.
        let a = rt("claude-opus-5-5", "https://a.example/v1", None);
        assert_eq!((a.context_window_tokens, a.max_tokens), (M, 64_000));
        let b = rt("some-model", "https://b.example/v1", None);
        assert_eq!((b.context_window_tokens, b.max_tokens), (DEFAULT_WINDOW, DEFAULT_OUTPUT));
        assert_eq!(rt("gpt-4o", "https://b.example/v1", None).max_tokens, 16_384);
        assert_eq!(rt("gemini-2.5-pro", "https://b.example/v1", Some("high")).max_tokens, 64_000);
        // A local server writes until it is done.
        let l = rt("qwen3:8b", "http://127.0.0.1:1/v1", None);
        assert_eq!((l.context_window_tokens, l.max_tokens), (131_072, 0));
        learn_window(&l, 8_192);
        assert_eq!(rt("qwen3:8b", "http://127.0.0.1:1/v1", None).context_window_tokens, 8_192);
        // Another server keeps its own numbers.
        assert_eq!(rt("qwen3:8b", "http://127.0.0.1:2/v1", None).context_window_tokens, 131_072);
        // What the user set stays, unless the provider says it cannot be.
        let mut c = rt("qwen3:8b", "http://127.0.0.1:3/v1", None);
        (c.context_window_tokens, c.max_tokens) = (50_000, 5_000);
        apply(&mut c);
        assert_eq!((c.context_window_tokens, c.max_tokens), (50_000, 5_000));
        learn_window(&c, 16_384);
        learn_output(&c, 4_000);
        refresh(&mut c);
        assert_eq!((c.context_window_tokens, c.max_tokens), (16_384, 4_000));
    }

    #[test]
    fn the_web_app_of_gemini_takes_less_than_the_api() {
        let of = |provider: &str, window: u32| {
            let mut c = crate::config::Config::default();
            c.agents.defaults.provider = provider.into();
            c.agents.defaults.model = "gemini-3.1-pro".into();
            c.agents.defaults.context_window_tokens = window;
            c.providers.insert(provider.into(), crate::config::ProviderConfig { api_key: Some("k".into()), ..Default::default() });
            crate::config::resolve_model_runtime(&c, None)
        };
        let web = of("gemini_web", 0);
        assert_eq!((web.backend.as_str(), web.context_window_tokens), ("gemini_web", 128_000));
        assert!(crate::context::budget(&web).compact_at < 110_000, "summed up where it was before");
        assert_eq!(of("gemini", 0).context_window_tokens, MI);
        // Whoever knows that their account takes more may say so.
        assert_eq!(of("gemini_web", 900_000).context_window_tokens, 900_000);
    }

    #[test]
    fn refused_fields_are_remembered_once() {
        let r = rt("m", "http://127.0.0.1:4/v1", None);
        assert!(learn_refused(&r, "temperature"));
        assert!(!learn_refused(&r, "temperature"));
        assert!(refused(&r).contains("temperature"));
        assert!(refused(&rt("m2", "http://127.0.0.1:4/v1", None)).is_empty());
        // Refused again after it had been forgotten: that is news.
        change(&r.model, &r.api_base, true, |e| e.refused_ms = now() - 15 * DAY_MS);
        assert!(!refused(&r).contains("temperature"));
        assert!(learn_refused(&r, "temperature") && refused(&r).contains("temperature"));
        assert!(!learn_refused(&r, "temperature"));
    }

    #[test]
    fn a_server_that_says_why_an_answer_ends_is_remembered() {
        let base = format!("https://why-{}.example/v1", uuid::Uuid::new_v4().simple());
        let r = rt("m", &base, None);
        assert!(!says_why(&r));
        learn_says_why(&r, true);
        assert!(says_why(&r) && !says_why(&rt("another", &base, None)), "a relay asks another server for another model");
        assert!(serde_json::to_string(&entry(&r)).unwrap().contains("\"saysWhy\":true"), "also after a restart");
        learn_says_why(&r, false);
        assert!(!says_why(&r));
        // What an earlier version wrote down.
        let old: Entry = serde_json::from_value(json!({ "window": 5 })).unwrap();
        assert!(!old.says_why);
    }

    #[test]
    fn a_refusal_of_tools_is_kept_for_an_hour_and_in_memory() {
        let r = rt("m", "https://brief.example/v1", None);
        assert!(learn_refused(&r, "tools") && !learn_refused(&r, "tools"));
        assert!(refused(&r).contains("tools"));
        let e = entry(&r);
        assert!(!serde_json::to_string(&e).unwrap().contains("tools"), "never written down");
        assert!(e.fresh(now() + HOUR_MS + 1_000).briefly.is_empty());
        forget_refused(&r, "tools");
        assert!(refused(&r).is_empty() && learn_refused(&r, "tools"));
        // What an earlier version wrote down for two weeks.
        let old: Entry = serde_json::from_value(json!({ "refused": ["temperature", "tools"], "refusedMs": now() })).unwrap();
        assert_eq!(old.fresh(now()).refused, ["temperature".to_string()].into());
        for (model, yes) in [("deepseek-ai/deepseek-v4.1-flash-1017", true), ("deepseek-v4-1-flash-1017", true), ("Qwen/Qwen3-Coder", true), ("gemma:2b", false), ("llama3:8b", false)] {
            assert_eq!(surely_takes_tools(model), yes, "{model}");
        }
    }

    #[test]
    fn deepseek_gets_room_to_think() {
        let of = |effort: Option<&str>| rt("deepseek-ai/deepseek-v4.1-flash-1017", "https://relay.example/v1", effort);
        assert_eq!((of(None).max_tokens, of(Some("max")).max_tokens, of(Some("none")).max_tokens), (256_000, 256_000, 32_000));
        assert!(crate::context::input_budget(&of(Some("max"))) >= 970_000, "the conversation keeps its room");
        assert_eq!(rt("gpt-5.2", "https://relay.example/v1", Some("max")).max_tokens, 64_000);
        assert_eq!(rt("deepseek-chat", "https://relay.example/v1", None).max_tokens, 32_000);
    }

    #[test]
    fn a_refused_level_and_a_guess_last_an_hour_and_are_never_written_down() {
        let mut c = crate::config::Config::default();
        c.agents.defaults.provider = "box".into();
        c.agents.defaults.model = "deepseek-v4.1-flash".into();
        let base = format!("https://relay-{}.example/v1", uuid::Uuid::new_v4().simple());
        c.providers.insert("box".into(), crate::config::ProviderConfig { api_key: Some("k".into()), api_base: Some(base.clone()), ..Default::default() });
        let mut rt = crate::config::resolve_model_runtime(&c, None);
        assert_eq!((rt.max_tokens, instead_of_level(&rt, "xhigh")), (256_000, None));
        learn_level(&rt, "xhigh", Some("high"));
        learn_level(&rt, "max", None);
        guess_output(&rt, 64_000);
        assert_eq!((instead_of_level(&rt, "XHigh"), instead_of_level(&rt, "max"), instead_of_level(&rt, "low")), (Some(Some("high".into())), Some(None), None));
        assert!(refused(&rt).contains("effort:xhigh") && !refused(&rt).contains("reasoning_effort"));
        refresh(&mut rt);
        assert_eq!((rt.max_tokens, larger_output(&rt)), (64_000, None), "not more than what worked");
        guess_output(&rt, 8_000);
        refresh(&mut rt);
        assert_eq!((rt.max_tokens, larger_output(&rt)), (8_000, Some(32_000)), "it was only a guess");
        let e = entry(&rt);
        let written = serde_json::to_string(&e).unwrap();
        assert!(!written.contains("xhigh") && !written.contains("8000"), "{written}");
        let later = e.fresh(now() + HOUR_MS + 1_000);
        assert!(later.briefly.is_empty() && later.guess == (0, 0));
        // What the server named counts for the day.
        learn_output(&rt, 65_536);
        assert!(serde_json::to_string(&entry(&rt)).unwrap().contains("65536"));
    }

    #[test]
    fn old_knowledge_is_dropped() {
        let e = Entry { window: 5, output: 6, listed_window: 7, listed_output: 8, listed_ms: 10 * DAY_MS, refused: ["x".to_string()].into(), briefly: [("tools".to_string(), 0)].into(), guess: (9, 0), ..Default::default() };
        let f = e.fresh(15 * DAY_MS);
        assert_eq!((f.window, f.listed_window, f.refused.len(), f.briefly.len(), f.guess), (0, 7, 0, 0, (0, 0)));
    }

    #[test]
    fn a_limit_that_had_its_day_does_not_come_back_with_a_new_one() {
        let base = format!("https://day-{}.example/v1", uuid::Uuid::new_v4().simple());
        let of = || rt("deepseek-v4-flash", &base, None);
        let days = |n: i64| change("deepseek-v4-flash", &base, true, |e| e.learned_ms -= n * DAY_MS);
        assert_eq!(of().context_window_tokens, M);
        // Both on one day: both count.
        learn_window(&of(), 90_000);
        learn_output(&of(), 20_000);
        assert_eq!((of().context_window_tokens, of().max_tokens), (90_000, 20_000));
        days(2);
        assert_eq!((of().context_window_tokens, of().max_tokens), (M, 256_000));
        // The server names its most output again: nobody has spoken of the window.
        learn_output(&of(), 65_536);
        assert_eq!((of().context_window_tokens, of().max_tokens), (M, 65_536));
        days(2);
        learn_window(&of(), 900_000);
        assert_eq!((of().context_window_tokens, of().max_tokens), (900_000, 256_000));
        // Nor is it written down that way.
        assert_eq!(with_store(|m| m[&key("deepseek-v4-flash", &base)].output), 0);
    }

    #[test]
    fn model_lists_of_several_providers() {
        assert_eq!(listed_limits(&json!({"id": "a", "context_length": 131072, "top_provider": {"max_completion_tokens": 32768}})), (131_072, 32_768));
        assert_eq!(listed_limits(&json!({"id": "a", "context_window": 131072, "max_completion_tokens": 65536})), (131_072, 65_536));
        assert_eq!(listed_limits(&json!({"id": "claude", "max_input_tokens": 1000000, "max_tokens": 128000})), (M, 128_000));
        assert_eq!(listed_limits(&json!({"id": "a", "max_model_len": 4096})), (4_096, 0));
        assert_eq!(listed_limits(&json!({"id": "a", "max_tokens": 4096})), (0, 0));
        assert_eq!(listed_limits(&json!({"id": "a", "loaded_context_length": 8192, "max_context_length": 262144})), (8_192, 0));
        let r = rt("a", "http://127.0.0.1:5/v1", None);
        note_listing(&r, &json!({"data": [{"id": "a", "context_length": 65536}, {"id": "b"}]}));
        assert_eq!(rt("a", "http://127.0.0.1:5/v1", None).context_window_tokens, 65_536);
    }

    #[test]
    fn more_output_for_a_second_try() {
        let mut r = rt("claude-sonnet-4-5", "https://c.example/v1", None);
        assert_eq!(r.max_tokens, 64_000);
        assert_eq!(larger_output(&r), None);
        (r.max_tokens, r.output_auto) = (4_096, false);
        assert_eq!(larger_output(&r), Some(32_000));
        let l = rt("x", "http://127.0.0.1:6/v1", None);
        assert_eq!(larger_output(&l), None);
    }

    #[test]
    fn a_server_that_cuts_the_prompt_is_noticed() {
        let r = rt("tiny", "http://localhost:7/v1", None);
        assert!(cut_by_server(&r, 12_000, 4_096).is_some());
        assert!(cut_by_server(&r, 12_000, 4_096).is_none(), "said once");
        assert_eq!(rt("tiny", "http://localhost:7/v1", None).context_window_tokens, 4_096);
        assert!(cut_by_server(&r, 12_000, 11_000).is_none());
        assert!(cut_by_server(&rt("tiny", "https://d.example/v1", None), 12_000, 4_096).is_none());
        assert_eq!(ollama_show(&json!({"parameters": "stop \"x\"\nnum_ctx                        16384", "model_info": {"qwen3.context_length": 40960}})), (Some(16_384), Some(40_960)));
    }

    #[test]
    fn local_addresses() {
        for (b, yes) in [("http://localhost:11434/v1", true), ("http://192.168.1.5:8000/v1", true), ("http://[::1]:1/v1", true), ("http://nas.local/v1", true), ("https://api.openai.com/v1", false), ("https://8.8.8.8/v1", false)] {
            assert_eq!(is_local(&rt("m", b, None)), yes, "{b}");
        }
    }
}
