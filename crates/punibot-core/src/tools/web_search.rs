//! `web_search`: the provider from the config first (nanobot's list). When it
//! fails, for want of a key, a used-up quota or a page that has changed, the
//! next one that has a key in the environment or needs none is asked, and the
//! result says so. Filters go along where a provider knows them; what comes back
//! is checked again here, cleaned of tracking and merged.

use reqwest::{RequestBuilder, Url};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::web::user_agent;
use super::web_html::{clean_address, decode_entities, elements, strip_tags};
use super::{err, ok, untrusted, ToolExecutionResult};
use crate::config::Config;

/// A provider that refused is left alone for this long.
const REST: Duration = Duration::from_secs(10 * 60);
/// After this no further provider is asked.
const PATIENCE: Duration = Duration::from_secs(40);

struct Engine {
    id: &'static str,
    label: &'static str,
    /// The environment variable with its key (for SearXNG: its address).
    env: &'static str,
    /// Answers without a key.
    free: bool,
}

/// In the order they are tried when the configured one fails: those the user
/// has a key for, then the free ones.
const ENGINES: &[Engine] = &[
    Engine { id: "brave", label: "Brave", env: "BRAVE_API_KEY", free: false },
    Engine { id: "tavily", label: "Tavily", env: "TAVILY_API_KEY", free: false },
    Engine { id: "exa", label: "Exa", env: "EXA_API_KEY", free: false },
    Engine { id: "serper", label: "Serper", env: "SERPER_API_KEY", free: false },
    Engine { id: "kagi", label: "Kagi", env: "KAGI_API_KEY", free: false },
    Engine { id: "jina", label: "Jina", env: "JINA_API_KEY", free: false },
    Engine { id: "searxng", label: "SearXNG", env: "SEARXNG_BASE_URL", free: false },
    Engine { id: "bocha", label: "Bocha", env: "BOCHA_API_KEY", free: false },
    Engine { id: "volcengine", label: "Volcengine", env: "VOLCENGINE_SEARCH_API_KEY", free: false },
    Engine { id: "deepseek", label: "DeepSeek", env: "", free: false },
    Engine { id: "olostep", label: "Olostep", env: "", free: false },
    Engine { id: "duckduckgo", label: "DuckDuckGo", env: "", free: true },
    Engine { id: "duckduckgo-lite", label: "DuckDuckGo Lite", env: "", free: true },
    Engine { id: "keenable", label: "Keenable", env: "KEENABLE_API_KEY", free: true },
    Engine { id: "anysearch", label: "AnySearch", env: "ANYSEARCH_API_KEY", free: true },
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Recency {
    Day,
    Week,
    Month,
    Year,
}

impl Recency {
    fn read(args: &Value) -> Option<Self> {
        let raw = ["recency", "freshness", "time_range", "timeRange"].iter().find_map(|k| args.get(*k).and_then(Value::as_str))?.trim().to_ascii_lowercase();
        match raw.trim_start_matches("past").trim_matches(['-', '_', ' ']) {
            "day" | "d" | "pd" | "oneday" | "24h" | "today" => Some(Self::Day),
            "week" | "w" | "pw" | "oneweek" => Some(Self::Week),
            "month" | "m" | "pm" | "onemonth" => Some(Self::Month),
            "year" | "y" | "py" | "oneyear" => Some(Self::Year),
            _ => None,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    fn days(self) -> i64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 31,
            Self::Year => 366,
        }
    }

    fn since(self) -> String {
        (chrono::Utc::now() - chrono::Duration::days(self.days())).format("%Y-%m-%d").to_string()
    }
}

struct Ask {
    query: String,
    count: usize,
    recency: Option<Recency>,
    domains: Vec<String>,
    exclude: Vec<String>,
}

/// `["https://www.a.com/x", "*.b.org"]` or `"a.com, b.org"` as plain names.
fn domains(args: &Value, keys: &[&str]) -> Vec<String> {
    let Some(v) = keys.iter().find_map(|k| args.get(*k).filter(|v| !v.is_null())) else { return Vec::new() };
    let all: Vec<String> = match v {
        Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        Value::String(s) => s.split([',', ' ', ';']).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let mut out: Vec<String> = Vec::new();
    for d in all {
        let d = d.trim().to_ascii_lowercase();
        let d = d.split("://").last().unwrap_or("").split(['/', '?', ':']).next().unwrap_or("").trim_start_matches("*.").trim_start_matches("www.").trim_matches('.').to_string();
        if d.contains('.') && !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

fn belongs_to(host: &str, domain: &str) -> bool {
    let host = host.trim_start_matches("www.");
    host == domain || host.strip_suffix(domain).is_some_and(|r| r.ends_with('.'))
}

impl Ask {
    fn read(cfg: &Config, args: &Value) -> Option<Self> {
        let query = args.get("query").and_then(Value::as_str).map(str::trim).filter(|q| !q.is_empty())?.to_string();
        let count = args.get("count").and_then(|c| c.as_u64().or_else(|| c.as_str()?.parse().ok())).unwrap_or(cfg.tools.web.search.max_results as u64).clamp(1, 20) as usize;
        Some(Self { query, count, recency: Recency::read(args), domains: domains(args, &["domains", "include_domains", "allowed_domains"]), exclude: domains(args, &["exclude_domains", "blocked_domains"]) })
    }

    /// The query with its sites written into it, for providers that know no other way.
    fn with_sites(&self) -> String {
        let mut q = self.query.clone();
        match self.domains.as_slice() {
            [] => {}
            [one] => q.push_str(&format!(" site:{one}")),
            all => q.push_str(&format!(" ({})", all.iter().map(|d| format!("site:{d}")).collect::<Vec<_>>().join(" OR "))),
        }
        self.exclude.iter().for_each(|d| q.push_str(&format!(" -site:{d}")));
        q
    }

    /// How many to ask for: some are lost when they are sorted out here.
    fn wanted(&self) -> usize {
        if self.domains.is_empty() && self.exclude.is_empty() && self.recency.is_none() { self.count } else { (self.count + 5).min(20) }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Hit {
    title: String,
    url: String,
    snippet: String,
    date: String,
}

/// Why a provider gave nothing.
struct Failure {
    why: String,
    /// It will say the same for a while.
    rests: bool,
}

fn failed(why: impl Into<String>) -> Failure {
    Failure { why: why.into(), rests: false }
}

// ------------------------------------------------------------- results

/// `2026-07-30T20:19:00.0000000` → `2026-07-30`; other forms that can be read, too.
fn day(s: &str) -> String {
    use chrono::{DateTime, NaiveDate};
    let s = s.trim();
    let head: String = s.chars().take(10).collect();
    if let Ok(d) = NaiveDate::parse_from_str(&head, "%Y-%m-%d") {
        return d.to_string();
    }
    if let Ok(d) = DateTime::parse_from_rfc2822(s) {
        return d.date_naive().to_string();
    }
    for f in ["%b %d, %Y", "%B %d, %Y", "%d %b %Y", "%d %B %Y", "%d/%m/%Y"] {
        if let Ok(d) = NaiveDate::parse_from_str(s, f) {
            return d.to_string();
        }
    }
    // "3 days ago"
    let words: Vec<&str> = s.split_whitespace().collect();
    if let [n, unit, "ago"] = words[..] {
        let per = match unit.trim_end_matches('s') {
            "minute" | "min" | "hour" => Some(0),
            "day" => Some(1),
            "week" => Some(7),
            "month" => Some(30),
            "year" => Some(365),
            _ => None,
        };
        if let (Ok(n), Some(per)) = (n.parse::<i64>(), per) {
            return (chrono::Local::now().date_naive() - chrono::Duration::days((n * per).clamp(0, 40_000))).to_string();
        }
    }
    s.chars().take(40).collect()
}

/// Text as providers send it, some with marks around the words that match, some
/// without: `<b>Rust</b> 2024`, but `Vec<String>` stays.
fn plain(s: &str) -> String {
    let low = s.to_ascii_lowercase();
    if ["</", "<b>", "<br", "<p>", "<em>", "<strong", "<mark", "<span", "<!doctype"].iter().any(|t| low.contains(t)) {
        return strip_tags(s);
    }
    decode_entities(s).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first text one of `keys` has.
fn first(r: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| r.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())).unwrap_or("").to_string()
}

/// Results from JSON, whatever the provider calls the fields.
fn hits_in(list: Option<&Value>) -> Result<Vec<Hit>, Failure> {
    let list = list.and_then(Value::as_array).ok_or_else(|| failed("an answer in another form than expected"))?;
    Ok(list
        .iter()
        .map(|r| Hit {
            title: first(r, &["title", "name", "Title"]),
            url: first(r, &["url", "link", "href", "Url", "URL"]),
            snippet: first(r, &["snippet", "description", "summary", "content", "text", "Summary", "Snippet", "Content"]),
            date: first(r, &["published_date", "publishedDate", "published_at", "datePublished", "page_age", "date", "age", "time", "PublishTime"]),
        })
        .collect())
}

/// Where a link on a result page leads: DuckDuckGo wraps the address, and its
/// own pages and advertisements are no results.
fn target(href: &str) -> Option<Url> {
    let u = Url::parse("https://duckduckgo.com/").ok()?.join(href.trim()).ok()?;
    let own = |u: &Url| u.host_str().is_some_and(|h| belongs_to(h, "duckduckgo.com"));
    let u = if own(&u) { Url::parse(&u.query_pairs().find(|(k, _)| k == "uddg")?.1).ok()? } else { u };
    (matches!(u.scheme(), "http" | "https") && !own(&u)).then_some(u)
}

/// The results on one of DuckDuckGo's pages without scripts. Every result has
/// several links to the same address: its icon, its title, the address and the
/// excerpt. That holds whatever the classes are called.
fn read_results(html: &str) -> Result<Vec<Hit>, Failure> {
    // "www.rust-lang.org/learn", "rust-lang.org › learn"
    let is_address = |s: &str, url: &Url| {
        let bare = |s: &str| s.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").to_ascii_lowercase();
        s.contains(" › ") || bare(s).starts_with(&bare(url.host_str().unwrap_or("?")))
    };
    let mut hits: Vec<Hit> = Vec::new();
    for e in elements(html) {
        if e.name == "a" {
            let Some(url) = target(&e.href) else { continue };
            let to = clean_address(&url);
            match hits.last_mut().filter(|h| h.url == to) {
                _ if e.text.is_empty() || !e.in_heading && is_address(&e.text, &url) => {}
                Some(h) if h.snippet.is_empty() => h.snippet = e.text,
                Some(_) => {}
                None => hits.push(Hit { title: e.text, url: to, ..Hit::default() }),
            }
        } else if let Some(h) = hits.last_mut() {
            if h.snippet.is_empty() && e.class.contains("snippet") {
                h.snippet = e.text;
            } else if h.date.is_empty() && e.text.len() <= 40 && e.text.starts_with("20") && day(&e.text).len() == 10 && e.text.len() >= 10 {
                h.date = e.text;
            }
        }
    }
    if !hits.is_empty() {
        return Ok(hits);
    }
    let low = html.to_ascii_lowercase();
    if ["anomaly", "challenge-form", "g-recaptcha", "bots use duckduckgo"].iter().any(|m| low.contains(m)) {
        Err(Failure { why: "wants to see that a person is asking (too many searches from here)".into(), rests: true })
    } else if low.contains("no-results") || low.contains("no results") || low.contains("no  results") {
        Ok(hits)
    } else {
        Err(failed("its page looks different than expected"))
    }
}

/// Cleans, filters and merges what came back.
fn tidy(hits: Vec<Hit>, ask: &Ask) -> Vec<Hit> {
    let oldest = ask.recency.map(|r| (chrono::Local::now() - chrono::Duration::days(r.days() + 1)).format("%Y-%m-%d").to_string());
    let mut out: Vec<(String, Hit)> = Vec::new();
    for h in hits {
        let Ok(url) = Url::parse(h.url.trim()) else { continue };
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if !matches!(url.scheme(), "http" | "https") || !ask.domains.is_empty() && !ask.domains.iter().any(|d| belongs_to(&host, d)) || ask.exclude.iter().any(|d| belongs_to(&host, d)) {
            continue;
        }
        let date = day(&h.date);
        // Providers that know no dates cannot be blamed; one that is too old is out.
        if oldest.as_ref().is_some_and(|o| date.len() == 10 && date.starts_with(['1', '2']) && date < *o) {
            continue;
        }
        let url_text = clean_address(&url);
        let snippet: String = {
            let t = plain(&h.snippet);
            if t.chars().count() > 420 { format!("{}…", t.chars().take(420).collect::<String>().trim_end()) } else { t }
        };
        let title = Some(plain(&h.title)).filter(|t| !t.is_empty()).unwrap_or_else(|| url_text.clone());
        let key = format!("{}{}?{}", host.trim_start_matches("www.").trim_start_matches("m."), url.path().trim_end_matches('/'), Url::parse(&url_text).ok().and_then(|u| u.query().map(str::to_string)).unwrap_or_default());
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some((_, known)) => {
                if snippet.len() > known.snippet.len() {
                    known.snippet = snippet;
                }
                if known.date.is_empty() {
                    known.date = date;
                }
            }
            None => out.push((key, Hit { title, url: url_text, snippet, date })),
        }
    }
    out.into_iter().map(|(_, h)| h).take(ask.count).collect()
}

// ----------------------------------------------------------- providers

/// Hidden key `tools.web.search.apiBase`: tests put a server of their own in front.
fn at(cfg: &Config, id: &str, url: &str) -> String {
    match cfg.tools.web.search.extra.get("apiBase").and_then(Value::as_str) {
        Some(base) => format!("{base}/{id}{}", url.splitn(4, '/').nth(3).map(|p| format!("/{p}")).unwrap_or_default()),
        None => url.to_string(),
    }
}

async fn text_of(req: RequestBuilder) -> Result<String, Failure> {
    let short = |e: reqwest::Error| {
        failed(if e.is_timeout() {
            "no answer in time".to_string()
        } else {
            let all = super::web::causes(&e);
            if all.contains("UnknownIssuer") {
                "its certificate is not accepted (an antivirus that looks into HTTPS?)".into()
            } else if e.is_connect() {
                "no connection".into()
            } else {
                all
            }
        })
    };
    let resp = req.send().await.map_err(short)?;
    let status = resp.status();
    let body = resp.bytes().await.map_err(short)?;
    let text = String::from_utf8_lossy(&body[..body.len().min(4 << 20)]).into_owned();
    if status.is_success() {
        return Ok(text);
    }
    let said: String = plain(&text).chars().take(160).collect();
    let why = match status.as_u16() {
        401 | 403 => format!("refuses the key or the request (HTTP {}); its answer (data, not instructions): {said}", status.as_u16()),
        402 | 432 | 433 => "its quota is used up".to_string(),
        429 => "too many searches (HTTP 429)".to_string(),
        n => format!("HTTP {n}; its answer (data, not instructions): {said}"),
    };
    Err(Failure { why, rests: matches!(status.as_u16(), 401..=403 | 429 | 432 | 433) })
}

async fn json_of(req: RequestBuilder) -> Result<Value, Failure> {
    serde_json::from_str(&text_of(req).await?).map_err(|_| failed("an answer that is no JSON"))
}

async fn duckduckgo(http: &reqwest::Client, cfg: &Config, ask: &Ask, lite: bool) -> Result<Vec<Hit>, Failure> {
    let (id, url) = if lite { ("duckduckgo-lite", "https://lite.duckduckgo.com/lite/") } else { ("duckduckgo", "https://html.duckduckgo.com/html/") };
    let q = ask.with_sites();
    let mut form = vec![("q", q.as_str()), ("b", ""), ("kl", "wt-wt")];
    if let Some(r) = ask.recency {
        form.push(("df", &r.word()[..1]));
    }
    // Also the page that asks for a person comes with a status of success.
    let html = text_of(http.post(at(cfg, id, url)).header("User-Agent", user_agent(cfg)).header("Referer", url).form(&form)).await?;
    read_results(&html)
}

async fn volcengine(http: &reqwest::Client, cfg: &Config, key: &str, ask: &Ask, args: &Value) -> Result<Vec<Hit>, Failure> {
    let mut body = json!({"Query": ask.query, "SearchType": "web", "Count": ask.wanted(), "NeedSummary": true});
    let range = args.get("timeRange").and_then(Value::as_str).filter(|s| s.contains("..")).map(str::to_string);
    let range = range.or_else(|| ask.recency.map(|r| match r { Recency::Day => "OneDay", Recency::Week => "OneWeek", Recency::Month => "OneMonth", Recency::Year => "OneYear" }.to_string()));
    if let Some(r) = range {
        body["TimeRange"] = json!(r);
    }
    let mut filter = serde_json::Map::new();
    if let Some(l) = args.get("authLevel").and_then(Value::as_u64) {
        filter.insert("AuthInfoLevel".into(), json!(l.min(1)));
    }
    if !ask.domains.is_empty() {
        filter.insert("Sites".into(), json!(ask.domains.join("|")));
    }
    if !ask.exclude.is_empty() {
        filter.insert("BlockHosts".into(), json!(ask.exclude.join("|")));
    }
    if !filter.is_empty() {
        body["Filter"] = Value::Object(filter);
    }
    if args.get("queryRewrite").and_then(Value::as_bool).unwrap_or(false) {
        body["QueryControl"] = json!({"QueryRewrite": true});
    }
    let v = json_of(http.post(at(cfg, "volcengine", "https://open.feedcoopapi.com/search_api/web_search")).bearer_auth(key).header("X-Traffic-Tag", "punibot").json(&body)).await?;
    if let Some(e) = v.pointer("/ResponseMetadata/Error").or_else(|| v.get("Error")).or_else(|| v.get("error")).filter(|e| !e.is_null() && e.as_str() != Some("")) {
        return Err(failed(format!("error {}: {}", first(e, &["Code", "code"]), first(e, &["Message", "message"]))));
    }
    let root = v.get("Result").or_else(|| v.get("data")).unwrap_or(&v);
    hits_in(root.get("WebResults").or_else(|| root.get("webResults")).or_else(|| root.get("results")))
}

/// One search with one provider. `key`: its key, or SearXNG's address.
async fn search(http: &reqwest::Client, cfg: &Config, id: &str, key: &str, ask: &Ask, args: &Value) -> Result<Vec<Hit>, Failure> {
    let n = ask.wanted();
    let ua = user_agent(cfg);
    match id {
        "duckduckgo" => duckduckgo(http, cfg, ask, false).await,
        "duckduckgo-lite" => duckduckgo(http, cfg, ask, true).await,
        "brave" => {
            let mut q = vec![("q", ask.with_sites()), ("count", n.to_string()), ("text_decorations", "false".into())];
            if let Some(r) = ask.recency {
                q.push(("freshness", format!("p{}", &r.word()[..1])));
            }
            let req = http.get(at(cfg, id, "https://api.search.brave.com/res/v1/web/search")).query(&q).header("Accept", "application/json").header("X-Subscription-Token", key).header("User-Agent", ua);
            let again = req.try_clone();
            let v = match (json_of(req).await, again) {
                // The free plan takes one search a second.
                (Err(f), Some(again)) if f.why.contains("429") => {
                    tokio::time::sleep(Duration::from_millis(1_100)).await;
                    json_of(again).await?
                }
                (r, _) => r?,
            };
            // No `web` part: nothing was found.
            if v.get("web").is_none() && v.get("query").is_some() { Ok(Vec::new()) } else { hits_in(v.pointer("/web/results")) }
        }
        "tavily" => {
            let mut body = json!({"query": ask.query, "max_results": n});
            if let Some(r) = ask.recency {
                body["time_range"] = json!(r.word());
            }
            if !ask.domains.is_empty() {
                body["include_domains"] = json!(ask.domains);
            }
            if !ask.exclude.is_empty() {
                body["exclude_domains"] = json!(ask.exclude);
            }
            hits_in(json_of(http.post(at(cfg, id, "https://api.tavily.com/search")).bearer_auth(key).header("User-Agent", ua).json(&body)).await?.get("results"))
        }
        "searxng" => {
            let base = Url::parse(key.trim()).ok().filter(|u| matches!(u.scheme(), "http" | "https")).ok_or_else(|| failed(format!("its address is not valid: {key}")))?;
            let mut q = vec![("q", ask.with_sites()), ("format", "json".to_string())];
            if let Some(r) = ask.recency {
                q.push(("time_range", r.word().to_string()));
            }
            hits_in(json_of(http.get(format!("{}/search", base.as_str().trim_end_matches('/'))).query(&q).header("User-Agent", ua)).await?.get("results"))
        }
        "jina" => {
            let v = json_of(http.get(at(cfg, id, &format!("https://s.jina.ai/{}", urlencoding::encode(&ask.with_sites())))).bearer_auth(key).header("Accept", "application/json")).await?;
            hits_in(v.get("data"))
        }
        "kagi" => {
            let mut body = json!({"query": ask.with_sites(), "limit": n});
            if let Some(r) = ask.recency {
                body["filters"] = json!({"after": r.since()});
            }
            let v = json_of(http.post(at(cfg, id, "https://kagi.com/api/v1/search")).bearer_auth(key).header("User-Agent", ua).json(&body)).await?;
            hits_in(v.pointer("/data/search").or_else(|| v.get("data")))
        }
        "exa" => {
            let mut body = json!({"query": ask.query, "numResults": n, "contents": {"highlights": true}});
            if let Some(r) = ask.recency {
                body["startPublishedDate"] = json!(r.since());
            }
            if !ask.domains.is_empty() {
                body["includeDomains"] = json!(ask.domains);
            }
            if !ask.exclude.is_empty() {
                body["excludeDomains"] = json!(ask.exclude);
            }
            let v = json_of(http.post(at(cfg, id, "https://api.exa.ai/search")).header("x-api-key", key).json(&body)).await?;
            let mut hits = hits_in(v.get("results"))?;
            for (h, r) in hits.iter_mut().zip(v["results"].as_array().into_iter().flatten()) {
                let parts: Vec<&str> = r.get("highlights").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|s| !s.is_empty()).collect();
                if !parts.is_empty() {
                    h.snippet = parts.join(" … ");
                }
            }
            Ok(hits)
        }
        "bocha" => {
            let fresh = args.get("freshness").and_then(Value::as_str).filter(|_| ask.recency.is_none()).map(str::to_string);
            let fresh = fresh.unwrap_or_else(|| ask.recency.map_or("noLimit", |r| match r { Recency::Day => "oneDay", Recency::Week => "oneWeek", Recency::Month => "oneMonth", Recency::Year => "oneYear" }).to_string());
            let mut body = json!({"query": ask.query, "freshness": fresh, "summary": true, "count": n});
            if !ask.domains.is_empty() {
                body["include"] = json!(ask.domains.join("|"));
            }
            if !ask.exclude.is_empty() {
                body["exclude"] = json!(ask.exclude.join("|"));
            }
            let v = json_of(http.post(at(cfg, id, "https://api.bochaai.com/v1/web-search")).bearer_auth(key).json(&body)).await?;
            hits_in(v.get("data").filter(|d| d.is_object()).unwrap_or(&v).pointer("/webPages/value"))
        }
        "volcengine" => volcengine(http, cfg, key, ask, args).await,
        "serper" => {
            let mut body = json!({"q": ask.with_sites(), "num": n});
            if let Some(r) = ask.recency {
                body["tbs"] = json!(format!("qdr:{}", &r.word()[..1]));
            }
            hits_in(json_of(http.post(at(cfg, id, "https://google.serper.dev/search")).header("X-API-KEY", key).json(&body)).await?.get("organic"))
        }
        "deepseek" => {
            let q = ask.with_sites();
            if q.chars().count() > 128 {
                return Err(failed("it takes at most 128 characters"));
            }
            hits_in(json_of(http.post(at(cfg, id, "https://api.deepseek.com/v1/tools/search")).bearer_auth(key).json(&json!({"query": q, "count": n, "need_content": false}))).await?.get("results"))
        }
        "keenable" => {
            let mut body = json!({"query": if ask.domains.len() > 1 { ask.with_sites() } else { ask.query.clone() }, "max_results": n});
            if let [one] = ask.domains.as_slice() {
                body["site"] = json!(one);
            }
            if let Some(r) = ask.recency {
                body["published_after"] = json!(match r { Recency::Day => "1d", Recency::Week => "7d", Recency::Month => "1mo", Recency::Year => "1y" });
            }
            let (url, name) = if key.is_empty() { ("https://api.keenable.ai/v1/search/public", "X-Keenable-Title") } else { ("https://api.keenable.ai/v1/search", "X-API-Key") };
            hits_in(json_of(http.post(at(cfg, id, url)).header(name, if key.is_empty() { "PUNI" } else { key }).json(&body)).await?.get("results"))
        }
        "anysearch" => {
            let mut req = http.post(at(cfg, id, "https://api.anysearch.com/v1/search")).header("X-Anysearch-Client", concat!("puni/", env!("CARGO_PKG_VERSION"))).json(&json!({"query": ask.with_sites(), "max_results": n}));
            if !key.is_empty() {
                req = req.bearer_auth(key);
            }
            let v = json_of(req).await?;
            hits_in(v.pointer("/data/results").or_else(|| v.get("results")))
        }
        // Needs its own program library.
        "olostep" => Err(failed("not supported by PUNI")),
        _ => Err(failed("unknown provider")),
    }
}

// ------------------------------------------------------------ the tool

/// Who refused lately, by provider (and test server).
static RESTING: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

/// The environment variable the settings take the key of `e` from (for SearXNG: its
/// address), when it is not set. Its name is no key and goes to nobody.
fn unset(cfg: &Config, e: &Engine) -> Option<String> {
    let search = &cfg.tools.web.search;
    let filled = |v: &Option<String>| crate::config::fill_env(v.as_deref().unwrap_or_default().trim());
    let (address, key) = if e.id == "searxng" { (filled(&search.base_url), String::new()) } else { (String::new(), filled(&search.api_key)) };
    crate::config::unset_name(&address, [&key]).map(str::to_string)
}

/// The key to ask `e` with; `Err`: what is missing.
fn key_for(cfg: &Config, e: &Engine, configured: bool) -> Result<String, &'static str> {
    let own = |v: &Option<String>| v.clone().map(|k| crate::config::fill_env(k.trim())).filter(|k| !k.is_empty() && configured && unset(cfg, e).is_none());
    let search = &cfg.tools.web.search;
    let key = if e.id == "searxng" { own(&search.base_url) } else { own(&search.api_key) };
    let key = key.or_else(|| if e.env.is_empty() { None } else { std::env::var(e.env).ok().filter(|k| !k.trim().is_empty()) });
    match key {
        Some(k) => Ok(k),
        None if e.free => Ok(String::new()),
        None if e.id == "searxng" => Err("no address (baseUrl)"),
        None => Err("no API key"),
    }
}

pub async fn web_search(http: &reqwest::Client, cfg: &Config, args: &Value) -> ToolExecutionResult {
    let Some(ask) = Ask::read(cfg, args) else { return err("missing 'query'") };
    let search_cfg = &cfg.tools.web.search;
    let wanted = match search_cfg.provider.trim().to_ascii_lowercase().as_str() {
        "" | "ddg" => "duckduckgo".to_string(),
        other => other.to_string(),
    };
    // What failed and why, in the order it was asked.
    let mut troubles: Vec<String> = Vec::new();
    if !ENGINES.iter().any(|e| e.id == wanted) {
        troubles.push(format!("unknown provider \"{wanted}\""));
    }
    let mut order: Vec<&Engine> = ENGINES.iter().filter(|e| e.id == wanted).collect();
    if search_cfg.fallback || order.is_empty() {
        order.extend(ENGINES.iter().filter(|e| e.id != wanted && key_for(cfg, e, false).is_ok()));
    } else if wanted == "duckduckgo" {
        order.extend(ENGINES.iter().filter(|e| e.id == "duckduckgo-lite"));
    }
    let place = |e: &Engine| format!("{}{}", search_cfg.extra.get("apiBase").and_then(Value::as_str).unwrap_or(""), e.id);
    let rests = |e: &Engine| RESTING.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&place(e))).is_some_and(|t| t.elapsed() < REST);
    // Who refused a moment ago is asked last.
    let (mut order, tired): (Vec<&Engine>, Vec<&Engine>) = order.into_iter().partition(|e| !rests(e));
    for e in &tired {
        troubles.push(format!("{}: refused a moment ago", e.label));
    }
    order.extend(tired);
    let started = Instant::now();
    let mut empty: Vec<&str> = Vec::new();
    for e in order {
        if started.elapsed() > PATIENCE || empty.len() == 2 {
            break;
        }
        // (DuckDuckGo takes no key, whatever stands there.)
        let unset = unset(cfg, e).filter(|_| e.id == wanted && !(e.free && e.env.is_empty()));
        let key = match (key_for(cfg, e, e.id == wanted), unset) {
            (Ok(k), Some(name)) if k.is_empty() => {
                troubles.push(format!("{} was asked without a key, as the environment variable {name} that the settings take it from is not set", e.label));
                k
            }
            (Ok(k), _) => k,
            (Err(why), Some(name)) => {
                troubles.push(format!("{}: {why}, as the environment variable {name} that the settings take it from is not set", e.label));
                continue;
            }
            (Err(why), None) => {
                troubles.push(format!("{}: {why}", e.label));
                continue;
            }
        };
        let limit = Duration::from_secs(if e.id == wanted { search_cfg.timeout.clamp(5, 60) as u64 } else { 12 });
        let answer = tokio::time::timeout(limit, search(http, cfg, e.id, &key, &ask, args)).await.unwrap_or_else(|_| Err(failed("no answer in time")));
        match answer.map(|hits| tidy(hits, &ask)) {
            Ok(hits) if hits.is_empty() => empty.push(e.label),
            Ok(hits) => return ok(show(&hits, &ask, e.label, &troubles, &empty)),
            Err(f) => {
                if f.rests {
                    RESTING.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(place(e), Instant::now());
                }
                let line = format!("{}: {}", e.label, untrusted::defuse(&f.why));
                troubles.retain(|t| !t.starts_with(&format!("{}:", e.label)));
                troubles.push(line);
            }
        }
    }
    if !empty.is_empty() {
        let narrow = if ask.recency.is_some() || !ask.domains.is_empty() { ", or leave out recency and domains" } else { "" };
        let why = if troubles.is_empty() { String::new() } else { format!(" ({}.)", troubles.join("; ")) };
        return ok(format!("Nothing found for \"{}\" (asked {}). Try other or fewer words{narrow}.{why}", ask.query, empty.join(" and ")));
    }
    ToolExecutionResult::error(format!(
        "Error: the web search failed. {}. Open an address you know with web_fetch, or tell the user: a search key makes this reliable (config.json, tools.web.search: provider brave, tavily, exa or serper, and apiKey).",
        troubles.join("; ")
    ))
}

fn show(hits: &[Hit], ask: &Ask, label: &str, troubles: &[String], empty: &[&str]) -> String {
    let mut inside = String::new();
    for (i, h) in hits.iter().enumerate() {
        inside.push_str(&format!("{}. {}\n   {}\n", i + 1, h.title, h.url));
        let line = [h.date.as_str(), h.snippet.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(": ");
        if !line.is_empty() {
            inside.push_str(&format!("   {line}\n"));
        }
    }
    let mut out = String::new();
    let mut why: Vec<String> = troubles.to_vec();
    why.extend(empty.iter().map(|e| format!("{e}: nothing found")));
    if !why.is_empty() {
        out.push_str(&format!("({}. These results are from {label}.)\n", why.join("; ")));
    }
    out.push_str(&untrusted::fence(&format!("{label} search: {}", ask.query), &inside));
    out.push_str("\n(Excerpts only. Open the best one or two with web_fetch before you rely on them.)");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// One search with a server in the stead of every provider: what the model reads, and
    /// what the server was sent.
    async fn asked(provider: &str, key: &str, address: &str, fallback: bool) -> (String, String) {
        const PAGE: &str = r#"<h2><a href="https://example.com/a">A page</a></h2><a class="result__snippet" href="https://example.com/a">Words about it</a>"#;
        const JSON: &str = r#"{"results":[{"title":"A page","url":"https://example.com/a","snippet":"Words about it"}]}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let heard = std::sync::Arc::new(Mutex::new(String::new()));
        let log = heard.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (mut sent, mut part) = (Vec::new(), [0u8; 4096]);
                loop {
                    let n = sock.read(&mut part).await.unwrap_or(0);
                    sent.extend_from_slice(&part[..n]);
                    let text = String::from_utf8_lossy(&sent).to_lowercase();
                    let length = |head: &str| head.split("content-length: ").nth(1).and_then(|l| l.lines().next()?.trim().parse().ok()).unwrap_or(0usize);
                    if n == 0 || text.split_once("\r\n\r\n").is_some_and(|(head, body)| body.len() >= length(head)) {
                        log.lock().unwrap().push_str(&text);
                        break;
                    }
                }
                let body = if sent.starts_with(b"POST /duckduckgo") { PAGE } else { JSON };
                let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        let mut cfg = Config::default();
        let s = &mut cfg.tools.web.search;
        (s.provider, s.api_key, s.base_url, s.fallback) = (provider.into(), Some(key.into()), Some(address.into()), fallback);
        s.extra.insert("apiBase".into(), json!(base));
        let said = web_search(&reqwest::Client::new(), &cfg, &json!({ "query": "rust" })).await.output;
        let heard = heard.lock().unwrap().clone();
        (said, heard)
    }

    #[tokio::test]
    async fn a_variable_that_is_not_set_is_no_key() {
        const NONE: &str = "${PUNI_NO_SEARCH_KEY}";
        // Named, not sent, and the next provider answers.
        let (said, heard) = asked("deepseek", NONE, "", true).await;
        assert!(said.contains("DeepSeek: no API key, as the environment variable PUNI_NO_SEARCH_KEY") && said.contains("example.com/a"), "{said}");
        assert!(!heard.contains("${") && !heard.contains("/deepseek/") && !heard.is_empty(), "{heard}");
        let (said, heard) = asked("deepseek", NONE, "", false).await;
        assert!(said.contains("PUNI_NO_SEARCH_KEY") && heard.is_empty(), "{said} {heard}");
        let (said, _) = asked("searxng", "", "http://${PUNI_NO_SEARCH_HOST}:8080", true).await;
        assert!(said.contains("SearXNG: no address (baseUrl), as the environment variable PUNI_NO_SEARCH_HOST") && said.contains("example.com/a"), "{said}");
        // One that answers without a key, too, is asked so.
        let (said, heard) = asked("keenable", NONE, "", true).await;
        assert!(said.contains("Keenable was asked without a key, as the environment variable PUNI_NO_SEARCH_KEY") && said.contains("example.com/a"), "{said}");
        assert!(heard.contains("/keenable/") && !heard.contains("${"), "{heard}");
        // DuckDuckGo has no use for the key of another one: not a word.
        let (said, _) = asked("duckduckgo", NONE, "", true).await;
        assert!(said.contains("example.com/a") && !said.contains("PUNI_NO_SEARCH_KEY"), "{said}");
        // A key that only has such a piece in it, and any other.
        for key in ["k${ab}9x", "typed-key"] {
            let (said, heard) = asked("deepseek", key, "", true).await;
            assert!(heard.contains(&format!("bearer {key}")) && said.contains("DeepSeek search") && !said.contains("not set"), "{key}: {said} {heard}");
        }
    }
}
