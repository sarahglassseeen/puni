//! What a provider's error means and what to do about it: wait, shrink the
//! request, ask for less output, use another model, or tell the user. It also
//! reads what the text gives away: how long to wait, the size of the context
//! window, how much output is allowed, which request field was refused.
//!
//! Providers agree on nothing here, so most of this is patterns over their
//! words. The lists are put together from goose, opencode, openclaw and
//! hermes-agent (see NOTICE.md).

use regex::{Regex, RegexSet};
use reqwest::header::HeaderMap;
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Cancelled,
    NoApiKey,
    Network,
    /// No data arrived for longer than the idle timeout.
    Timeout,
    RateLimited,
    Server,
    Auth,
    BadRequest,
    /// The conversation does not fit into the model's context window.
    Overflow,
    /// The request body is too heavy for the server, usually its pictures.
    TooLarge,
    /// The allowance, the credit or the plan is used up: waiting seconds does not help.
    Quota,
    /// More output was asked for than the model may write.
    OutputCap,
    /// The provider's safety filter declined.
    Refused,
    /// There is no such model, or the key may not use it.
    NoModel,
    Other,
}

/// A limit named in an error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// The context window of the model (or of the account: tokens per minute).
    Window(u64),
    /// The most output tokens the model allows.
    Output(u64),
    /// The output that fits next to this very request.
    Room(u64),
}

#[derive(Debug, Clone)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    /// When the provider says to come back.
    pub retry_after: Option<Duration>,
    pub limit: Option<Limit>,
    /// The provider's own words, readable.
    pub message: String,
    /// The beginning of the answer as it came.
    pub body: String,
    /// Which model of a fallback chain it was.
    pub at: usize,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, status: None, retry_after: None, limit: None, message: message.into(), body: String::new(), at: 0 }
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "Cancelled")
    }

    /// An HTTP error answer.
    pub fn from_status(code: u16, retry_after: Option<Duration>, body: &str) -> Self {
        let mut e = Self::read(Some(code), body);
        e.message = format!("HTTP {code}: {}", e.message);
        e.retry_after = retry_after.max(e.retry_after);
        e
    }

    /// An error that came inside a stream that had started well.
    pub fn in_stream(body: &str) -> Self {
        Self::read(None, body)
    }

    fn read(status: Option<u16>, body: &str) -> Self {
        let lower = body.to_lowercase();
        let wait = wait_in_text(&lower);
        let (kind, limit) = classify(status, &lower, wait);
        Self { kind, status, retry_after: wait, limit, message: readable(body), body: body.chars().take(4_000).collect(), at: 0 }
    }

    /// Worth asking the same model again after a short wait.
    pub fn retryable(&self) -> bool {
        matches!(self.kind, ErrorKind::Network | ErrorKind::Timeout | ErrorKind::RateLimited | ErrorKind::Server)
    }

    /// Worth trying the next model in the fallback chain.
    pub fn should_fall_back(&self) -> bool {
        !matches!(self.kind, ErrorKind::Cancelled)
    }

    /// The request field the provider refuses, if that is what is wrong.
    pub fn refused_field(&self) -> Option<&'static str> {
        refused_field(if self.body.is_empty() { &self.message } else { &self.body })
    }

    /// Reasoning sent back from earlier calls is what the provider rejects.
    pub fn replay_rejected(&self) -> bool {
        let t = self.body.to_lowercase();
        (t.contains("signature") && t.contains("thinking"))
            || (t.contains("thinking") && t.contains("cannot be modified"))
            || (t.contains("encrypted") && t.contains("could not be verified"))
            || (t.contains("thought_signature") && (t.contains("invalid") || t.contains("missing")))
    }

    /// What happened and what can be done, in the app's language, with the
    /// provider's own words at the end.
    pub fn for_user(&self, provider: &str, model: &str) -> String {
        let vi = crate::island::ui_vi();
        let when = self.retry_after.filter(|d| d.as_secs() >= 5).map(|d| say_wait(d, vi)).unwrap_or_default();
        let text = match (self.kind, vi) {
            (ErrorKind::Cancelled | ErrorKind::NoApiKey, _) => return self.message.clone(),
            (ErrorKind::Auth, true) => format!("{provider} không chấp nhận khóa API hoặc lần đăng nhập này. Kiểm tra lại trong Cài đặt → Nhà cung cấp."),
            (ErrorKind::Auth, false) => format!("{provider} did not accept the API key or the sign-in. Check it in Settings → Providers."),
            (ErrorKind::Quota, true) => format!("Đã hết hạn mức hoặc số dư ở {provider}{when}. Nạp thêm, chờ kỳ mới, hoặc chọn model khác."),
            (ErrorKind::Quota, false) => format!("The allowance or balance at {provider} is used up{when}. Top up, wait for the next period, or choose another model."),
            (ErrorKind::RateLimited, true) => format!("{provider} đang giới hạn số lần gọi{when}. Chờ một lát rồi gửi lại, hoặc chọn model khác."),
            (ErrorKind::RateLimited, false) => format!("{provider} limits how often it can be asked{when}. Wait a little and send again, or choose another model."),
            (ErrorKind::Overflow, true) => format!("Cuộc trò chuyện dài hơn mức {model} đọc được, và rút gọn vẫn chưa đủ. Mở cuộc trò chuyện mới, hoặc chọn model có ngữ cảnh lớn hơn."),
            (ErrorKind::Overflow, false) => format!("This conversation is longer than {model} can read, and shortening it was not enough. Start a new chat or choose a model with a larger context."),
            (ErrorKind::TooLarge, true) => format!("Yêu cầu quá nặng với {provider}, thường là do ảnh. Gửi ít ảnh hơn hoặc ảnh nhỏ hơn."),
            (ErrorKind::TooLarge, false) => format!("The request is too heavy for {provider}, usually because of pictures. Send fewer or smaller ones."),
            (ErrorKind::OutputCap, true) => format!("{provider} không cho {model} viết dài đến mức đã đặt. Giảm độ dài trả lời trong Cài đặt → Model."),
            (ErrorKind::OutputCap, false) => format!("{provider} does not let {model} write as much as is set. Lower the output length in Settings → Model."),
            (ErrorKind::Refused, true) => format!("Bộ lọc an toàn của {provider} từ chối yêu cầu này. Diễn đạt lại, hoặc chọn model khác."),
            (ErrorKind::Refused, false) => format!("The safety filter of {provider} declined this request. Put it differently or choose another model."),
            (ErrorKind::NoModel, true) => format!("{provider} không có model {model}, hoặc khóa này không được dùng nó. Chọn model khác trong Cài đặt → Model."),
            (ErrorKind::NoModel, false) => format!("{provider} has no model {model}, or this key may not use it. Choose another one in Settings → Model."),
            (ErrorKind::Network, true) => format!("Không kết nối được tới {provider}. Kiểm tra mạng, proxy hoặc phần mềm chặn kết nối."),
            (ErrorKind::Network, false) => format!("{provider} cannot be reached. Check the network, the proxy, or software that blocks connections."),
            (ErrorKind::Timeout, true) => format!("{provider} không trả lời kịp. Gửi lại, hoặc chọn model nhanh hơn."),
            (ErrorKind::Timeout, false) => format!("{provider} did not answer in time. Send again or choose a faster model."),
            (ErrorKind::Server, true) => format!("{provider} đang gặp sự cố hoặc quá tải. Thử lại sau, hoặc chọn model khác."),
            (ErrorKind::Server, false) => format!("{provider} has a problem or is overloaded. Try again later or choose another model."),
            (ErrorKind::BadRequest | ErrorKind::Other, true) => format!("{provider} từ chối yêu cầu."),
            (ErrorKind::BadRequest | ErrorKind::Other, false) => format!("{provider} rejected the request."),
        };
        let said = self.message.trim();
        if said.is_empty() {
            return text;
        }
        let said: String = said.chars().take(500).collect();
        if vi { format!("{text}\n\nChi tiết: {said}") } else { format!("{text}\n\nDetails: {said}") }
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn say_wait(d: Duration, vi: bool) -> String {
    let s = d.as_secs();
    let text = match (s, vi) {
        (0..=90, true) => format!("{s} giây"),
        (0..=90, false) => format!("{s} s"),
        (91..=5400, true) => format!("{} phút", s.div_ceil(60)),
        (91..=5400, false) => format!("{} min", s.div_ceil(60)),
        (5401..=172_800, true) => format!("{} giờ", s.div_ceil(3600)),
        (5401..=172_800, false) => format!("{} h", s.div_ceil(3600)),
        (_, true) => format!("{} ngày", s.div_ceil(86_400)),
        (_, false) => format!("{} days", s.div_ceil(86_400)),
    };
    if vi { format!(", dùng lại được sau khoảng {text}") } else { format!(", available again in about {text}") }
}

// ---------------------------------------------------------------- patterns

/// Patterns over the lower-cased text.
fn set(patterns: &[&str]) -> RegexSet {
    RegexSet::new(patterns).expect("error patterns")
}

static OVERFLOW: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"prompt is too long",
        r"prompt (?:too long|exceeds max(?:imum)? length)",
        r"input (?:token )?(?:count |length )?(?:is )?too long",
        r"too large for the model'?s configured input limit",
        r"input tokens exceeds? the model'?s? context",
        r"exceed(?:s|ed)? (?:this |the )?(?:model'?s? )?(?:maximum |available )?context(?: |_)?(?:window|length|size|limit)",
        r"(?:maximum|max) context(?: length| window| size)?",
        r"input token count.*exceeds the maximum",
        r"number of input tokens exceeds",
        r"tokens in request more than max tokens allowed",
        r"maximum prompt length",
        r"reduce the length of (?:the |your )?(?:messages?|input|prompt)",
        r"requested input length \d+ exceeds",
        r"maximum allowed input length",
        r"longer than the (?:model'?s context length|maximum model length)",
        r"exceeds the max_model_len",
        r"exceeds the limit of \d+",
        r"context size has been exceeded",
        r"greater than the context length",
        r"inputs`? tokens \+ `?max_new_tokens`? must be",
        r"inputs must have less than \d+ tokens",
        r"context[_ ]window[_ ](?:exceed|limit)",
        r"exceeded model token limit",
        r"context[_ -]?length[_ -]?exceeded",
        r"context length is only \d+ tokens",
        r"input length.*exceeds?.*context",
        r"too large for model with \d+ maximum context length",
        r"but the configured context size is",
        r"range of input length should be",
        r"too many (?:input )?tokens",
        r"token limit exceeded",
        r"input length and `?max_tokens`? exceed context limit",
        r"上下文过长|上下文超出|超长",
    ])
});

/// Looks like an overflow and is none.
static NOT_OVERFLOW: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"^(?:throttling error|service unavailable):",
        r"rate[_ ]limit",
        r"too many requests",
        r"request (?:size|body|bodies|payload|entity)",
        r"max[_ ]tokens must be less than",
        r"too many tokens(?: per day)?, please wait",
        r"tokens per (?:minute|min|day)|\btpm\b",
        r"deadline exceeded|timed? ?out",
        r"too many (?:images|videos|documents|pages)",
    ])
});

static TOO_LARGE: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"request (?:entity|body|payload)?(?: is)? ?too large",
        r"request_too_large|payload too large|entity too large",
        r"request size exceeds|request exceeds the maximum (?:size|number of bytes)|exceeds the body size limit",
        r"request bodies must be at most",
        r"message size \(\d+ bytes\) exceeds",
        r"decoded body exceeds \d+ bytes",
        r"use a smaller request size",
        r"too many (?:images|videos|pdfs|documents)|too_many_images",
        r"at most \d+ (?:images?|pdfs?|videos?)",
        r"number of images.{0,60}(?:exceeds?|maximum)",
        r"image (?:exceeds|size|dimensions?|is too large).{0,80}(?:maximum|exceed|limit|max|mb|pixels)",
        r"many-image",
    ])
});

static QUOTA: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"insufficient[-_\s]?(?:quota|balance|credits?|funds|_user_quota)",
        r"(?:credit|credits|balance) (?:is |are )?too low|credit balance",
        r"payment required|payment_required",
        r"exceeded your current quota|quota[-_\s]?(?:exceeded|exhausted|used up|reached)|allocated quota exceeded",
        r"billing[_ ](?:error|hard|not|limit)|billing_hard_limit_reached|plans? (?:&|and) billing",
        r"creditlimitexceeded|usage_not_included|usage_limit_reached|usagelimiterror",
        r"budget (?:has been )?exceeded|out of budget|spend(?:ing)?[-_ ](?:limit|cap)|monthly spend",
        r"used all available credits|out of (?:credits|extra usage)|requires? more credits|no credits",
        r"\bhit your (?:[\w-]+ ){0,2}limit\b",
        r"\b(?:usage|daily|weekly|monthly)(?: usage| request| token)? limit",
        r"package has expired|subscription (?:has )?expired|plan does not (?:yet )?include|arrearage|account is in arrears",
        r"limit: 0\b",
        r"余额不足|欠费|额度(?:不足|已用尽)|配额(?:不足|已用尽)",
    ])
});

/// The period is long: a short wait in the same text does not help.
static LONG_PERIOD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"per[-_ ]?(?:day|week|month)|(?:daily|weekly|monthly)|perday|insufficient[-_ ]?(?:quota|balance|credit)|credit balance").expect("regex"));

static RATE: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"rate[-_ ]?limit",
        r"too many (?:concurrent )?requests",
        r"\bthrottl",
        r"concurrency limit",
        r"resource[-_ ]?exhausted",
        r"tokens per (?:minute|min|day)|requests per (?:minute|min|day)|\b[tr]pm\b",
        r"model_cooldown",
        r"请求过于频繁|调用频率|频率限制",
    ])
});

static OVERLOADED: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"overloaded",
        r"at capacity|capacity[-_ ]exhausted|no capacity",
        r"high demand|high load|server (?:is )?busy",
        r"(?:temporarily|currently|service)[-_ ]unavailable",
        r"upstream (?:error|connect|request)|no healthy upstream",
        r"internal[-_ ](?:server[-_ ])?error|server_error|bad gateway|gateway time-?out",
        r"try again later|please try again|retry your request",
    ])
});

static NO_MODEL: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"(?:unknown|invalid|no such|nonexistent) model",
        r"model[-_ ]?not[-_ ]?(?:found|exist|available|supported)",
        r"\bmodel\b.{0,120}?\b(?:not found|does(?: not|n't) exist|is not available|not exist)",
        r"\bmodel\b.{0,120}?\b(?:was|is|has been) (?:retired|deprecated|decommissioned|discontinued)",
        r"no endpoints found for",
        r"is not a valid model",
        r"model_decommissioned|not_found_error",
        r"do(?:es)? not have access to (?:the |this )?model|model is not supported when using",
    ])
});

static AUTH: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"(?:invalid|incorrect|missing|expired|wrong)[-_ ](?:x-)?api[-_ ]?key|api[-_ ]?key(?: is)?[-_ ](?:invalid|not[-_ ]valid|expired|missing|revoked|disabled)",
        r"authentication[-_ ](?:error|failed|required)|unauthori[sz]ed|unauthenticated",
        r"invalid[-_ ](?:access )?token|token (?:has |is )?expired|invalid credentials|no auth credentials",
        r"permission[-_ ]denied|permission_error|access denied",
    ])
});

static REFUSED: LazyLock<RegexSet> = LazyLock::new(|| {
    set(&[
        r"content[-_ ]?(?:filter|policy)|content management policy",
        r"safety (?:system|filter|policy|reasons)|responsible[-_ ]?ai",
        r"prohibited_content|data_inspection_failed|inappropriate content",
        r"violates? (?:our |the )?(?:usage|content|safety) polic",
    ])
});

/// "Limit 30000, Used 28000, Requested 5000": a request above the whole limit never fits.
static ASKED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"limit:?\s*([\d,]+)\D{1,12}?(?:used:?\s*[\d,]+\D{1,12}?)?requested:?\s*(?:about\s*)?([\d,]+)").expect("regex"));

fn num(s: &str) -> Option<u64> {
    s.chars().filter(char::is_ascii_digit).collect::<String>().parse().ok()
}

/// What an error means, from its status and its lower-cased text.
fn classify(status: Option<u16>, t: &str, wait: Option<Duration>) -> (ErrorKind, Option<Limit>) {
    use ErrorKind::*;
    let never_fits = || {
        let c = ASKED.captures(t)?;
        let (limit, asked) = (num(&c[1])?, num(&c[2])?);
        (asked > limit && limit > 0).then_some((Overflow, Some(Limit::Window(limit))))
    };
    // Quota words with a wait of a few seconds are an ordinary rate limit (Gemini's free tier).
    let spent = || QUOTA.is_match(t) && (LONG_PERIOD.is_match(t) || wait.is_none_or(|w| w > Duration::from_secs(600)));
    let overflow = || {
        if !OVERFLOW.is_match(t) || NOT_OVERFLOW.is_match(t) {
            return None;
        }
        Some((Overflow, window_in(t).map(Limit::Window)))
    };
    let cap = || match output_cap(t)? {
        Some(l) => Some((OutputCap, Some(l))),
        None => Some((OutputCap, None)),
    };
    match status {
        Some(402) => match afford(t) {
            Some(n) if n >= 1_000 => (OutputCap, Some(Limit::Room(n))),
            _ if wait.is_some_and(|w| w <= Duration::from_secs(600)) && !LONG_PERIOD.is_match(t) => (RateLimited, None),
            _ => (Quota, None),
        },
        Some(429) => never_fits().unwrap_or(if spent() { (Quota, None) } else { (RateLimited, None) }),
        Some(401) => (if spent() { Quota } else { Auth }, None),
        Some(403) => {
            let kind = if spent() {
                Quota
            } else if NO_MODEL.is_match(t) {
                NoModel
            } else if wait.is_some() || RATE.is_match(t) {
                RateLimited
            } else {
                Auth
            };
            (kind, None)
        }
        Some(404) => (if spent() { Quota } else if NO_MODEL.is_match(t) { NoModel } else { BadRequest }, None),
        Some(408) => (Timeout, None),
        Some(409 | 425) => (RateLimited, None),
        Some(413) => never_fits().or_else(overflow).unwrap_or((TooLarge, None)),
        Some(500..=599) => overflow().unwrap_or((if spent() { Quota } else { Server }, None)),
        _ => {
            if TOO_LARGE.is_match(t) {
                return (TooLarge, None);
            }
            if let Some(found) = never_fits().or_else(cap).or_else(overflow) {
                return found;
            }
            let kind = if AUTH.is_match(t) {
                Auth
            } else if spent() {
                Quota
            } else if RATE.is_match(t) {
                RateLimited
            } else if refused_field(t).is_some() {
                BadRequest
            } else if NO_MODEL.is_match(t) {
                NoModel
            } else if REFUSED.is_match(t) {
                Refused
            } else if status.is_none() || (OVERLOADED.is_match(t) && !t.contains("invalid")) {
                // Inside a stream, what cannot be told apart is worth another try.
                Server
            } else {
                BadRequest
            };
            (kind, None)
        }
    }
}

/// OpenRouter: "You requested up to 64000 tokens, but can only afford 5333."
fn afford(t: &str) -> Option<u64> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"can only afford ([\d,]+)").expect("regex"));
    // A little less: the price of the prompt is an estimate.
    num(&RE.captures(t)?[1]).map(|n| n.saturating_sub(n / 20))
}

/// The context window an overflow text names.
fn window_in(t: &str) -> Option<u64> {
    static RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"\+\s*[\d,]+\s*>\s*([\d,]{4,})",
            r"max_model_len\s*(?:is\s*)?[:=(]?\s*([\d,]{4,})",
            r"maximum model length\s*(?:is|of)?\s*[:=(]?\s*([\d,]{4,})",
            r"available context size\s*\(([\d,]{4,})",
            r"(?:maximum|max) (?:context )?(?:length|size|window|prompt length)\s*(?:is|of|:)?\s*\(?([\d,]{4,})",
            r"context (?:length|size|window|limit)\s*(?:is|of|:)?\s*(?:only\s*)?\(?([\d,]{4,})",
            r#""n_ctx"\s*:\s*(\d{4,})"#,
            r">\s*([\d,]{4,})\s*(?:maximum|max|limit|token)",
            r"exceeds the (?:limit|maximum)(?: number of tokens allowed)? (?:of |\()([\d,]{4,})",
            r"([\d,]{4,})\s*(?:token)?\s*(?:context|limit)",
            r"([\d,]{4,})\s*(?:max(?:imum)?)\b",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("regex"))
        .collect()
    });
    RES.iter().find_map(|r| r.captures(t).and_then(|c| num(&c[1])).filter(|n| (1_024..=10_000_000).contains(n)))
}

/// `Some(limit)` when the error is about too much output being asked for.
#[allow(clippy::option_option)]
fn output_cap(t: &str) -> Option<Option<Limit>> {
    static ABOUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"max_?(?:output_?|completion_?|new_?)?tokens|maxoutputtokens|(?:completion|output) tokens|(?:in|for) the (?:completion|output)|output limit").expect("regex")
    });
    if !ABOUT.is_match(t) {
        return None;
    }
    // What the model allows.
    static MODEL: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"exceeds model(?:'s)? maximum output tokens\s*\(?\s*([\d,]+)",
            r">\s*([\d,]+)\s*,?\s*which is the maximum allowed number of output tokens",
            r"range of max_(?:completion_)?tokens (?:is|should be)\s*\[\s*\d+\s*,\s*([\d,]+)\s*\]",
            r"output limit (?:of|is)\s*([\d,]+)",
            r"supports at most\s+([\d,]+)\s*(?:completion |output )?tokens",
            r"max_?(?:completion_?|output_?)?tokens`?\s*(?:is limited to|must be less than or equal to|should be less than or equal to|cannot (?:exceed|be greater than)|must be (?:at most|<=)|must not exceed|<=)\s*`?([\d,]+)",
            r"maxoutputtokens.{0,80}?(?:exclusive|inclusive|up to|to)\s*([\d,]{4,})",
            r"maximum (?:value|number) (?:for|of) `?(?:max_?tokens|completion tokens|output tokens)`?\s*(?:is|:)\s*`?([\d,]+)",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("regex"))
        .collect()
    });
    if let Some(n) = MODEL.iter().find_map(|r| r.captures(t).and_then(|c| num(&c[1])).filter(|n| *n >= 256)) {
        return Some(Some(Limit::Output(n)));
    }
    // What is left next to this request. Too little room means the input is the problem.
    static WINDOW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"maximum context length (?:is|of)\s*([\d,]+)").expect("regex"));
    static INPUTS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            r"\(([\d,]+)\s+(?:tokens\s+)?in (?:the messages|your prompt|the prompt)\s*[;,]",
            r"\(([\d,]+)\s+of text input,\s*([\d,]+)\s+of tool input",
            r"your request has ([\d,]+) input tokens",
            r"([\d,]+) tokens from the input messages",
            r"prompt contains (?:at least )?([\d,]+) input tokens",
        ]
        .iter()
        .map(|p| Regex::new(p).expect("regex"))
        .collect()
    });
    if let Some(window) = WINDOW.captures(t).and_then(|c| num(&c[1])) {
        let input = INPUTS.iter().find_map(|r| r.captures(t)).map(|c| c.iter().skip(1).flatten().filter_map(|m| num(m.as_str())).sum::<u64>());
        return match input {
            Some(i) if window.saturating_sub(i) >= 1_024 => Some(Some(Limit::Room(window - i))),
            // The text names no share for the output, or leaves it none: too much input.
            _ => None,
        };
    }
    // Anthropic: "input length and `max_tokens` exceed context limit: 188240 + 21333 > 200000".
    static SUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"context limit:\s*([\d,]+)\s*\+\s*[\d,]+\s*>\s*([\d,]+)").expect("regex"));
    if let Some(c) = SUM.captures(t) {
        let room = num(&c[2])?.saturating_sub(num(&c[1])?);
        return (room >= 1_024).then_some(Some(Limit::Room(room)));
    }
    static AVAILABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"available[_ ]tokens[:\s]+([\d,]+)").expect("regex"));
    if let Some(n) = AVAILABLE.captures(t).and_then(|c| num(&c[1])).filter(|n| *n >= 1_024) {
        return Some(Some(Limit::Room(n)));
    }
    // It is about the output, but no number: the caller asks for less.
    static WORDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"max_?(?:completion_?|output_?)?tokens`?'?\s*(?:is too (?:large|high)|must be|should be|value|exceeds)|invalid (?:value for )?`?max_?tokens|maximum allowed number of output tokens").expect("regex")
    });
    (WORDS.is_match(t) && refused_field(t).is_none()).then_some(None)
}

// ---------------------------------------------------------------- refused fields

/// Fields PUNI sends that some server may not know. Longer names first.
const FIELDS: &[&str] = &[
    "max_completion_tokens",
    "max_output_tokens",
    "eager_input_streaming",
    "parallel_tool_calls",
    "reasoning_content",
    "reasoning_effort",
    "prompt_cache_key",
    "reasoning_split",
    "enable_thinking",
    "stream_options",
    "cache_control",
    "extra_content",
    "output_config",
    "tool_choice",
    "temperature",
    "max_tokens",
    "thinking",
    "reasoning",
    "verbosity",
    "include",
    "store",
];

/// The field (or the kind of input) an error text says the model or the
/// server does not take. Besides the names in [`FIELDS`]: "images", "tools",
/// "thinking.enabled", "thinking.disabled", "thinking.adaptive", and
/// "use_max_completion_tokens".
pub fn refused_field(body: &str) -> Option<&'static str> {
    static REJECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"unsupported|not supported|unknown|unrecogni[sz]ed|not permitted|extra_forbidden|extra (?:fields|inputs)|unexpected|does ?n[o']t support|not allowed|is deprecated|no longer supported|not compatible|cannot be (?:used|set|specified)|only the default|requires --enable-auto-tool-choice|no endpoints found that support").expect("regex")
    });
    static WORDS: LazyLock<Vec<(&'static str, Regex)>> =
        LazyLock::new(|| FIELDS.iter().map(|f| (*f, Regex::new(&format!(r"(?:^|[^a-z0-9_]){f}(?:[^a-z0-9_]|$)")).expect("regex"))).collect());
    let t = body.to_lowercase();
    if !REJECT.is_match(&t) {
        return None;
    }
    static TOOLS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:not|n't) support (?:tools|tool[- _]?(?:use|call)|function)|(?:tools?|tool (?:use|calling)|function calling) (?:is|are) not (?:supported|enabled)|support tool use|requires --enable-auto-tool-choice|tools? (?:is|are) unsupported").expect("regex")
    });
    static IMAGES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:not|n't) support (?:image|vision|multi-?modal|visual)|(?:image|image_url|vision|multi-?modal)(?: input| content)?s? (?:is|are) not (?:supported|allowed)|support image input|(?:unsupported|unknown|unexpected|invalid).{0,40}image_url|image_url.{0,60}(?:unsupported|not supported|unknown|unexpected)|image input is not supported").expect("regex")
    });
    if TOOLS.is_match(&t) {
        return Some("tools");
    }
    if IMAGES.is_match(&t) {
        return Some("images");
    }
    for kind in ["enabled", "disabled", "adaptive"] {
        if t.contains(&format!("thinking.type.{kind}\" is not supported")) || t.contains(&format!("thinking.type.{kind}\\\" is not supported")) || (kind == "adaptive" && t.contains("adaptive thinking is not supported")) {
            return Some(match kind {
                "enabled" => "thinking.enabled",
                "disabled" => "thinking.disabled",
                _ => "thinking.adaptive",
            });
        }
    }
    if t.contains("max_completion_tokens") && t.contains("max_tokens") && (t.contains("use 'max_completion_tokens'") || t.contains("use `max_completion_tokens`") || t.contains("use max_completion_tokens") || t.contains("use \\\"max_completion_tokens")) {
        return Some("use_max_completion_tokens");
    }
    // The field the error object names is the one.
    if let Some(p) = serde_json::from_str::<Value>(body).ok().and_then(|v| v.pointer("/error/param").and_then(Value::as_str).map(str::to_lowercase)) {
        if let Some((name, _)) = WORDS.iter().find(|(_, r)| r.is_match(&p)) {
            return Some(name);
        }
    }
    // "max_tokens: 200000 > 128000" names the field and refuses the value, not the field.
    WORDS.iter().filter(|(name, _)| !name.starts_with("max_")).find(|(_, r)| r.is_match(&t)).map(|(name, _)| *name)
}

// ---------------------------------------------------------------- waiting

/// "1h 5m", "20.5s", "900ms", "45 seconds", "6m0s" at the start of `s`.
fn duration(s: &str) -> Option<Duration> {
    static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\s,]*(?:and\s+)?(\d+(?:\.\d+)?)\s*([a-z]+)").expect("regex"));
    let mut rest = s;
    let mut total = 0.0f64;
    let mut any = false;
    while let Some(c) = PART.captures(rest) {
        let unit = match &c[2] {
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 0.001,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0,
            "d" | "day" | "days" => 86_400.0,
            _ => break,
        };
        total += c[1].parse::<f64>().ok()? * unit;
        any = true;
        rest = &rest[c.get(0)?.end()..];
    }
    (any && total.is_finite() && total < 1e8).then(|| Duration::from_secs_f64(total))
}

fn until(epoch_s: f64) -> Option<Duration> {
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    // Milliseconds are told apart by their size.
    let at = if epoch_s > 1e12 { epoch_s / 1000.0 } else { epoch_s };
    (at > 1e9 && at - now < 1e8).then(|| Duration::from_secs_f64((at - now).max(0.0)))
}

/// The wait an error text asks for (lower-cased text).
fn wait_in_text(t: &str) -> Option<Duration> {
    static FIELD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?:retrydelay|quotaresetdelay|resets_in_seconds|retry_after_seconds|retry_after|reset_after_seconds)"?\s*[:=]\s*"?(\d+(?:\.\d+)?)\s*([a-z]*)"#).expect("regex"));
    static AT_FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"resets?_at"?\s*[:=]\s*"?(\d{10,13})"#).expect("regex"));
    static WORDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:retry[- ]after|(?:try again|retry)(?: after)?(?: in)?|resets?(?: in| after)|available(?: again)? in|wait(?: for)?)\s*:?\s*(?:about |approximately )?").expect("regex"));
    static ISO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:resets?|again|available)(?:_at)?\W{0,4}(?:at|on)?\W{0,4}(\d{4}-\d\d-\d\dt[\d:.]+(?:z|[+-]\d\d:?\d\d))").expect("regex"));
    if let Some(c) = FIELD.captures(t) {
        let n: f64 = c[1].parse().ok()?;
        let secs = if &c[2] == "ms" { n / 1000.0 } else { n };
        return (secs < 1e8).then(|| Duration::from_secs_f64(secs));
    }
    if let Some(d) = WORDS.find_iter(t).find_map(|m| duration(&t[m.end()..])) {
        return Some(d);
    }
    if let Some(d) = AT_FIELD.captures(t).and_then(|c| c[1].parse().ok()).and_then(until) {
        return Some(d);
    }
    let iso = ISO.captures(t)?[1].to_uppercase();
    chrono::DateTime::parse_from_rfc3339(&iso).ok().and_then(|d| until(d.timestamp() as f64))
}

/// The wait the answer's headers ask for.
pub fn wait_in_headers(h: &HeaderMap, status: u16) -> Option<Duration> {
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).map(str::trim);
    let secs = |v: f64| (v.is_finite() && (0.0..1e8).contains(&v)).then(|| Duration::from_secs_f64(v));
    if let Some(d) = get("retry-after-ms").and_then(|v| v.parse::<f64>().ok()).and_then(|ms| secs(ms / 1000.0)) {
        return Some(d);
    }
    if let Some(v) = get("retry-after") {
        if let Some(d) = v.parse::<f64>().ok().and_then(secs) {
            return Some(d);
        }
        if let Ok(at) = chrono::DateTime::parse_from_rfc2822(v) {
            return until(at.timestamp() as f64);
        }
    }
    if status != 429 {
        return None;
    }
    // Resets count only for what is used up.
    [
        ("x-ratelimit-remaining-requests", "x-ratelimit-reset-requests"),
        ("x-ratelimit-remaining-tokens", "x-ratelimit-reset-tokens"),
        ("anthropic-ratelimit-requests-remaining", "anthropic-ratelimit-requests-reset"),
        ("anthropic-ratelimit-tokens-remaining", "anthropic-ratelimit-tokens-reset"),
        ("anthropic-ratelimit-input-tokens-remaining", "anthropic-ratelimit-input-tokens-reset"),
        ("anthropic-ratelimit-output-tokens-remaining", "anthropic-ratelimit-output-tokens-reset"),
    ]
    .iter()
    .filter(|(left, _)| get(left) == Some("0"))
    .filter_map(|(_, reset)| {
        let v = get(reset)?;
        duration(&v.to_lowercase()).or_else(|| chrono::DateTime::parse_from_rfc3339(v).ok().and_then(|d| until(d.timestamp() as f64)))
    })
    .max()
}

// ---------------------------------------------------------------- readable text

/// The message inside an error body: JSON in its many shapes, an HTML page's
/// title, or the text itself, shortened.
pub fn readable(body: &str) -> String {
    let t = body.trim();
    let clip = |s: &str| {
        let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if one.chars().count() > 600 { format!("{}…", one.chars().take(600).collect::<String>()) } else { one }
    };
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        let v = v.as_array().and_then(|a| a.first()).cloned().unwrap_or(v);
        let text = |p: &str| v.pointer(p).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let mut msg = ["/error/message", "/response/error/message", "/message", "/error_msg", "/error/msg", "/msg", "/error_description", "/detail", "/error", "/detail/message", "/detail/0/msg", "/errors/0/message", "/title"].iter().find_map(|p| text(p));
        // A gateway's "Provider returned error" hides the real one.
        if let Some(raw) = text("/error/metadata/raw") {
            let inner = readable(&raw);
            if msg.as_deref().is_none_or(|m| !m.contains(&inner)) {
                msg = Some(msg.map(|m| format!("{m}: {inner}")).unwrap_or(inner));
            }
        }
        let code = text("/error/code").or_else(|| text("/error/type")).or_else(|| text("/code"));
        return clip(&match (msg, code) {
            (Some(m), Some(c)) if !m.contains(&c) => format!("{m} ({c})"),
            (Some(m), _) => m,
            (None, Some(c)) => c,
            (None, None) => t.to_string(),
        });
    }
    let lower = t.get(..400).unwrap_or(t).to_lowercase();
    if lower.contains("<html") || lower.contains("<!doctype") {
        static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("regex"));
        return TITLE.captures(t).map(|c| clip(&c[1])).filter(|s| !s.is_empty()).unwrap_or_else(|| "an HTML page instead of an answer".into());
    }
    clip(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ErrorKind::*;

    fn of(status: u16, body: &str) -> (ErrorKind, Option<Limit>) {
        let e = ProviderError::from_status(status, None, body);
        (e.kind, e.limit)
    }

    #[test]
    fn too_long_conversations_are_told_apart() {
        for (status, body, window) in [
            (400, r#"{"error":{"message":"This model's maximum context length is 128000 tokens. However, your messages resulted in 130512 tokens. Please reduce the length of the messages.","code":"context_length_exceeded"}}"#, Some(128_000)),
            (400, r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213462 tokens > 200000 maximum"}}"#, Some(200_000)),
            (400, r#"{"error":{"code":400,"message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).","status":"INVALID_ARGUMENT"}}"#, Some(1_048_576)),
            (400, r#"{"error":{"code":400,"message":"request (9012 tokens) exceeds the available context size (8192 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":9012,"n_ctx":8192}}"#, Some(8_192)),
            (500, r#"{"error":"context size has been exceeded"}"#, None),
            (413, r#"{"error":{"message":"Request too large for model `openai/gpt-oss-120b` in organization `org` service tier `on_demand` on tokens per minute (TPM): Limit 8000, Requested 21345, please reduce your message size and try again.","type":"tokens","code":"rate_limit_exceeded"}}"#, Some(8_000)),
            (429, r#"{"error":{"message":"Request too large for gpt-4o on tokens per min (TPM): Limit 30,000, Requested 45,120. The input or output tokens must be reduced."}}"#, Some(30_000)),
            (422, "`inputs` tokens + `max_new_tokens` must be <= 4096. Given: 5000 `inputs` tokens and 512 `max_new_tokens`", None),
        ] {
            let (kind, limit) = of(status, body);
            assert_eq!(kind, Overflow, "{body}");
            assert_eq!(limit, window.map(Limit::Window), "{body}");
        }
        assert_eq!(of(413, "").0, TooLarge);
        assert_eq!(of(400, r#"{"error":{"message":"messages.0.content.3.image: image exceeds 5 MB maximum: 6291456 bytes > 5242880 bytes"}}"#).0, TooLarge);
    }

    #[test]
    fn too_much_output_is_not_too_much_input() {
        for (body, limit) in [
            (r#"{"error":{"message":"max_tokens: 200000 > 128000, which is the maximum allowed number of output tokens for claude-opus-4-8"}}"#, Some(Limit::Output(128_000))),
            (r#"{"error":{"message":"max_tokens is too large: 100000. This model supports at most 16384 completion tokens, whereas you provided 100000."}}"#, Some(Limit::Output(16_384))),
            (r#"{"error":{"message":"Invalid max_tokens value, the valid range of max_tokens is [1, 8192]"}}"#, Some(Limit::Output(8_192))),
            (r#"{"error":{"message":"`max_tokens` must be less than or equal to `32768`, the maximum value for `max_tokens` is less than the `context_window` for this model"}}"#, Some(Limit::Output(32_768))),
            (r#"{"message":"<400> InternalError.Algo.InvalidParameter: Range of max_tokens should be [1, 65536]"}"#, Some(Limit::Output(65_536))),
            (r#"{"error":{"message":"This model's maximum context length is 16384 tokens. However, you requested 20000 tokens (9000 in the messages, 11000 in the completion). Please reduce the length of the messages or completion."}}"#, Some(Limit::Room(7_384))),
            (r#"{"error":{"message":"input length and `max_tokens` exceed context limit: 188240 + 21333 > 200000, decrease input length or `max_tokens` and try again"}}"#, Some(Limit::Room(11_760))),
            (r#"{"error":{"message":"'max_tokens' or 'max_completion_tokens' is too large: 8192. This model's maximum context length is 32768 tokens and your request has 30000 input tokens (8192 > 32768 - 30000)."}}"#, Some(Limit::Room(2_768))),
        ] {
            assert_eq!(of(400, body), (OutputCap, limit), "{body}");
        }
        // No room left: the input is the problem.
        assert_eq!(of(400, r#"{"error":{"message":"input length and `max_tokens` exceed context limit: 199900 + 8192 > 200000, decrease input length"}}"#), (Overflow, Some(Limit::Window(200_000))));
        assert_eq!(of(402, r#"{"error":{"message":"This request requires more credits, or fewer max_tokens. You requested up to 64000 tokens, but can only afford 5333."}}"#), (OutputCap, Some(Limit::Room(5_067))));
        assert_eq!(of(402, r#"{"error":{"message":"Insufficient Balance"}}"#).0, Quota);
    }

    #[test]
    fn used_up_is_not_slow_down() {
        for (status, body) in [
            (429, r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","code":"insufficient_quota"}}"#),
            (400, r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#),
            (429, r#"{"error":{"code":429,"message":"You exceeded your current quota. * Quota exceeded for metric: generate_content_free_tier_requests, limit: 50 Please retry in 31.2s.","details":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]}}"#),
            (429, r#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":7200}}"#),
            (403, r#"{"error":{"message":"Key limit exceeded (monthly limit)."}}"#),
            (402, ""),
        ] {
            assert_eq!(of(status, body).0, Quota, "{body}");
        }
        let gemini = ProviderError::from_status(429, None, r#"{"error":{"code":429,"message":"You exceeded your current quota, please check your plan and billing details.","details":[{"quotaId":"GenerateRequestsPerMinutePerProjectPerModel-FreeTier"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"21s"}]}}"#);
        assert_eq!((gemini.kind, gemini.retry_after), (RateLimited, Some(Duration::from_secs(21))));
        let groq = ProviderError::from_status(429, Some(Duration::from_secs(2)), r#"{"error":{"message":"Rate limit reached for model `x` on tokens per minute (TPM): Limit 30000, Used 28000, Requested 5000. Please try again in 6.5s."}}"#);
        assert_eq!((groq.kind, groq.retry_after), (RateLimited, Some(Duration::from_millis(6_500))));
        assert_eq!(of(429, "").0, RateLimited);
    }

    #[test]
    fn other_kinds() {
        assert_eq!(of(401, "").0, Auth);
        assert_eq!(of(400, r#"[{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}]"#).0, Auth);
        assert_eq!(of(404, r#"{"error":{"message":"The model `gpt-9` does not exist or you do not have access to it.","code":"model_not_found"}}"#).0, NoModel);
        assert_eq!(of(400, r#"{"error":{"message":"foo/bar is not a valid model ID"}}"#).0, NoModel);
        assert_eq!(of(404, "<html><title>404 Not Found</title></html>").0, BadRequest);
        assert_eq!(of(400, r#"{"error":{"code":"content_filter","message":"The response was filtered due to the prompt triggering Azure OpenAI's content management policy."}}"#).0, Refused);
        assert_eq!(of(529, r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#).0, Server);
        assert_eq!(of(400, r#"{"error":{"message":"messages: text content blocks must be non-empty"}}"#).0, BadRequest);
        assert_eq!(ProviderError::in_stream(r#"{"error":{"type":"overloaded_error","message":"Overloaded"}}"#).kind, Server);
        assert_eq!(ProviderError::in_stream(r#"{"error":{"message":"Rate limit exceeded: free-models-per-min"}}"#).kind, RateLimited);
        assert!(ProviderError::from_status(429, None, "").retryable() && ProviderError::from_status(503, None, "").retryable());
        assert!(!ProviderError::from_status(401, None, "").retryable() && ProviderError::from_status(401, None, "").should_fall_back());
        assert!(!ProviderError::cancelled().should_fall_back());
    }

    #[test]
    fn refused_fields() {
        for (body, field) in [
            (r#"{"error":{"message":"Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.","param":"max_tokens","code":"unsupported_parameter"}}"#, Some("use_max_completion_tokens")),
            (r#"{"error":{"message":"Unsupported value: 'temperature' does not support 0.1 with this model. Only the default (1) value is supported.","param":"temperature"}}"#, Some("temperature")),
            (r#"{"detail":[{"type":"extra_forbidden","loc":["body","stream_options"],"msg":"Extra inputs are not permitted"}]}"#, Some("stream_options")),
            (r#"{"error":{"message":"'messages.2' : for 'role:assistant' the following must be satisfied[('messages.2' : property 'reasoning_content' is unsupported)]"}}"#, Some("reasoning_content")),
            (r#"{"error":{"message":"\"thinking.type.disabled\" is not supported for this model. Use \"thinking.type.adaptive\" and \"output_config.effort\" to control thinking behavior."}}"#, Some("thinking.disabled")),
            (r#"{"error":{"message":"registry.ollama.ai/library/gemma:2b does not support tools"}}"#, Some("tools")),
            (r#"{"object":"error","message":"\"auto\" tool choice requires --enable-auto-tool-choice and --tool-call-parser to be set"}"#, Some("tools")),
            (r#"{"error":{"message":"No endpoints found that support image input"}}"#, Some("images")),
            (r#"{"error":{"message":"Unknown parameter: 'prompt_cache_key'.","param":"prompt_cache_key"}}"#, Some("prompt_cache_key")),
            (r#"{"error":{"message":"max_tokens: 200000 > 128000, which is the maximum allowed number of output tokens"}}"#, None),
            (r#"{"error":{"message":"messages: at least one message is required"}}"#, None),
        ] {
            assert_eq!(refused_field(body), field, "{body}");
            if field.is_some() {
                assert_eq!(of(400, body).0, BadRequest, "{body}");
            }
        }
        let e = ProviderError::from_status(400, None, r#"{"error":{"message":"messages.5.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation."}}"#);
        assert!(e.replay_rejected() && e.kind == BadRequest);
    }

    #[test]
    fn waits() {
        let w = |t: &str| wait_in_text(t).map(|d| d.as_millis() as u64);
        assert_eq!(w("please try again in 20s"), Some(20_000));
        assert_eq!(w("try again in 1m30.5s."), Some(90_500));
        assert_eq!(w("please retry after 45 seconds"), Some(45_000));
        assert_eq!(w("limit resets in 2 hours and 5 minutes"), Some(7_500_000));
        assert_eq!(w("retry in 900ms"), Some(900));
        assert_eq!(w(r#"{"retry_after": 12}"#), Some(12_000));
        assert_eq!(w("please try again later"), None);
        assert_eq!(w("wait for it"), None);
        let soon = (chrono::Utc::now() + chrono::Duration::seconds(100)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true).to_lowercase();
        assert!(w(&format!("your limit resets at {soon}")).is_some_and(|ms| (90_000..=100_000).contains(&ms)));

        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-remaining-tokens", "0".parse().unwrap());
        h.insert("x-ratelimit-reset-tokens", "6m0s".parse().unwrap());
        h.insert("x-ratelimit-remaining-requests", "12".parse().unwrap());
        h.insert("x-ratelimit-reset-requests", "9h".parse().unwrap());
        assert_eq!(wait_in_headers(&h, 429), Some(Duration::from_secs(360)));
        assert_eq!(wait_in_headers(&h, 500), None);
        h.insert("retry-after", "3".parse().unwrap());
        assert_eq!(wait_in_headers(&h, 429), Some(Duration::from_secs(3)));
        h.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(wait_in_headers(&h, 429), Some(Duration::from_millis(250)));
        let mut h = HeaderMap::new();
        h.insert("retry-after", (chrono::Utc::now() + chrono::Duration::seconds(50)).to_rfc2822().parse().unwrap());
        assert!(wait_in_headers(&h, 503).is_some_and(|d| d.as_secs() >= 45 && d.as_secs() <= 50));
    }

    #[test]
    fn messages_are_readable() {
        assert_eq!(readable(r#"{"error":{"message":"Provider returned error","code":400,"metadata":{"raw":"{\"error\":{\"message\":\"bad thing\"}}"}}}"#), "Provider returned error: bad thing");
        assert_eq!(readable("<!DOCTYPE html><html><head><title>502 Bad Gateway</title></head></html>"), "502 Bad Gateway");
        assert_eq!(readable(r#"{"error":"boom"}"#), "boom");
        assert_eq!(readable(r#"{"error":{"message":"No.","type":"invalid_request_error"}}"#), "No. (invalid_request_error)");
        // Cut on a character, never inside one.
        assert!(readable(&"ế".repeat(2_000)).ends_with('…'));
        let e = ProviderError::from_status(402, None, r#"{"error":{"message":"Insufficient Balance"}}"#).for_user("DeepSeek", "deepseek-chat");
        assert!(e.contains("DeepSeek") && e.contains("Insufficient Balance"), "{e}");
    }
}
