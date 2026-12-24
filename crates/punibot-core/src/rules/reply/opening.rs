//! How an answer opens: an empty apology or "as an AI" goes, and with it only
//! what says nothing. "Xin lỗi vì mình đã xoá nhầm tệp." keeps its news.

use super::super::text::{comparable, item_mark, listed, sentences};

/// Apologies answers open with.
const APOLOGIES: &[&str] = &[
    "i apologize", "i apologise", "i do apologize", "i'm sorry", "i am sorry", "i'm so sorry", "i'm very sorry", "so sorry", "sorry", "apologies", "my apologies", "sincere apologies", "xin lỗi", "mình xin lỗi", "tôi xin lỗi", "em xin lỗi", "cho mình xin lỗi", "cho em xin lỗi", "rất xin lỗi",
    "thật xin lỗi", "thành thật xin lỗi", "chân thành xin lỗi", "bên em xin lỗi", "bên mình xin lỗi",
];
/// "As an AI, …": what a machine says about itself.
const DISCLAIMERS: &[&str] = &[
    "as an ai", "as a language model", "as a large language model", "as an artificial intelligence", "tôi chỉ là ai", "tôi chỉ là một ai", "mình chỉ là ai", "mình chỉ là một ai", "với tư cách là một ai", "với tư cách ai", "với tư cách là một trí tuệ nhân tạo", "với tư cách là ai", "là một ai",
    "là một mô hình ngôn ngữ", "là một trợ lý ai", "là một trí tuệ nhân tạo",
];
/// A refusal with nothing in it.
const REFUSALS: &[&str] = &["i cannot fulfill", "i can't fulfill"];
/// Said before an apology, and kept.
const BEFORE: &[&str] = &["dạ", "vâng", "ôi", "ồ", "à", "oh", "oops"];

/// The words of a text with where they stand.
fn words(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    static WORD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[\w'’]+").expect("word"));
    WORD.find_iter(text).map(|m| (m.range(), listed(&m.as_str().replace('’', "'")))).collect()
}

/// What an answer opens with.
struct Opening {
    kind: &'static [&'static str],
    /// Where the opening begins (behind "Dạ,") and where it ends.
    from: usize,
    to: usize,
}

/// The empty opening `text` begins with.
fn find(text: &str) -> Option<Opening> {
    // The words of the first lines are enough.
    let head = &text[..text.char_indices().nth(400).map_or(text.len(), |(i, _)| i)];
    let list = words(head);
    let skip = usize::from(list.first().is_some_and(|(_, w)| BEFORE.contains(&w.as_str())));
    let fits = |o: &str| o.split(' ').enumerate().all(|(k, w)| list.get(skip + k).is_some_and(|(_, x)| x == &listed(w))).then(|| o.split(' ').count());
    let best = [APOLOGIES, DISCLAIMERS, REFUSALS].into_iter().filter_map(|l| l.iter().filter_map(|o| fits(o)).max().map(|n| (n, l))).max_by_key(|(n, _)| *n)?;
    let (n, kind) = best;
    let (from, to) = (list[skip].0.start, list[skip + n - 1].0.end);
    let next = list.get(skip + n).map(|(_, w)| w.as_str());
    let behind = head[to..].trim_start_matches(['*', '_']).trim_start();
    // "Sorry nghĩa là xin lỗi." and "Xin lỗi là từ dùng khi …" explain the word.
    let then = list.get(skip + n + 1).map(|(_, w)| w.as_str());
    let explained = matches!(next, Some("nghĩa" | "means" | "is" | "từ")) || next == Some("là") && matches!(then, Some("từ" | "cách" | "một" | "lời" | "câu" | "cụm" | "gì" | "hành" | "điều"));
    if behind.starts_with(['=', ':', '"', '”']) && kind == APOLOGIES || explained && !behind.starts_with([',', '.', '!']) {
        return None;
    }
    // "Là một AI engineer, bạn cần …" is about somebody else.
    if kind == DISCLAIMERS {
        const GOES_ON: &[&str] = &[
            "language", "assistant", "model", "chatbot", "tôi", "mình", "em", "i", "we", "tạo", "nên", "thì", "và", "không", "chỉ", "của", "by", "created", "developed", "trained", "made", "được", "do", "my",
        ];
        if behind.starts_with(char::is_alphanumeric) && !next.is_some_and(|w| GOES_ON.contains(&w)) {
            return None;
        }
    }
    Some(Opening { kind, from, to })
}

/// The words of an empty opening at the beginning of `text`, as they stand there.
pub(super) fn empty_opening(text: &str) -> Option<String> {
    find(text).map(|o| text[o.from..o.to].to_string())
}

/// Whether what an apology is for says nothing: "sự bất tiện này", "the
/// delay", "đã để anh chờ lâu". Every word has to be one of courtesy: with
/// any other it says something.
fn courtesy(text: &str) -> bool {
    const WHAT: &[&str] = &[
        "tiện", "trễ", "chậm", "phiền", "chờ", "đợi", "muộn", "lẫn", "sót", "lầm", "đoạn", "rối", "delay", "delays", "inconvenience", "confusion", "trouble", "wait", "waiting", "hear", "bother", "interrupt", "interruption", "misunderstanding", "mix", "hassle", "late", "frustration",
    ];
    const AROUND: &[&str] = &[
        "sự", "việc", "những", "một", "cái", "bất", "gián", "nhầm", "sai", "hiểu", "rắc", "gây", "ra", "đã", "phải", "để", "làm", "bị", "cho", "anh", "chị", "bạn", "em", "mình", "tôi", "quý", "khách", "các", "này", "đó", "trên", "vừa", "rồi", "qua", "lâu", "dài", "quá", "hơi", "nhiều", "lắm", "rất", "nhé",
        "nha", "ạ", "trả", "lời", "phản", "hồi", "nếu", "có", "vì", "về", "do", "hà", "phức", "mọi", "người", "trong", "mấy", "ngày", "tuần", "tháng", "hôm", "nay", "lần", "trước", "đây", "the", "any", "this", "that", "for", "may", "have", "might", "caused", "cause", "causing", "keeping", "you", "your", "so",
        "very", "truly", "again", "about", "my", "our", "reply", "response", "to", "of", "all", "if", "it", "is", "was", "earlier", "previous", "slight", "long", "little", "bit", "up", "everyone", "in", "over", "past", "last", "few", "days", "week", "weeks", "today",
    ];
    let list = words(text);
    let what = |w: &str| WHAT.contains(&w);
    // Nothing but whom it is said to: "bạn nhé".
    if list.len() <= 3 && list.iter().all(|(_, w)| AROUND.contains(&w.as_str()) && !matches!(w.as_str(), "sai" | "nhầm")) {
        return true;
    }
    list.iter().all(|(_, w)| what(w) || AROUND.contains(&w.as_str())) && list.iter().any(|(_, w)| what(w))
}

/// `text` without an empty opening: only the words that say nothing go, the
/// whole sentence when nothing else is in it. Unchanged where only a new
/// sentence would help ("Sorry for breaking the build.").
fn cut(text: &str) -> Option<String> {
    let o = find(text)?;
    let first = sentences(text).into_iter().next()?;
    let end = first.end.max(o.to);
    let rest = text[end..].trim_start();
    // What stands in front of it stays ("Dạ, "), a mark of bold type only when
    // it is closed behind the opening ("**Xin lỗi vì mình đã xoá nhầm.** Mình …").
    let kept = text[..o.from].trim_end_matches(['*', '_']);
    let mark = &text[kept.len()..o.from];
    // The words behind the opening, without bold marks around it.
    let said = text[o.to..end].trim_start_matches(|c: char| !c.is_alphanumeric() && !matches!(c, '`' | '"' | '“' | '(' | '['));
    let bare = kept.trim().is_empty();
    let whole = |rest: &str| (!rest.is_empty()).then(|| if bare || stands_alone(rest) { rest.to_string() } else { format!("{kept}{}", lowered(rest)) });
    let put = |said: &str| {
        let open = if !mark.is_empty() && said.matches(mark).count() % 2 == 1 { mark } else { "" };
        Some(format!("{kept}{open}{}{}", if bare { capital(said) } else { said.to_string() }, &text[end..]))
    };
    // A code block behind it on the same line begins a line of its own.
    if let Some(at) = text[o.to..end].find("```") {
        return Some(text[o.to + at..].to_string());
    }
    let after_comma = |t: &str| t.split_once([',', ':', '—', '–']).map(|(_, r)| r.trim_start().to_string()).filter(|r| r.split_whitespace().count() >= 3);
    if o.kind == REFUSALS {
        return whole(rest);
    }
    if o.kind == DISCLAIMERS {
        // "As an AI language model, I …"
        return match after_comma(&text[o.to..end]) {
            Some(r) => put(&r),
            None => whole(rest),
        };
    }
    // "Xin lỗi anh vì …", "sorry, but …": whom it is said to and what joins it.
    const JOINS: &[&str] = &["vì", "về", "do", "bởi", "là", "rằng", "nhưng", "mà", "for", "that", "because", "about", "but", "as"];
    const WHOM: &[&str] = &["anh", "chị", "bạn", "các", "quý", "khách", "mọi", "người", "cả", "nhà", "nhé", "nha", "ạ", "nhiều", "lắm", "you", "all", "everyone", "again", "guys"];
    let list = words(said);
    let mut i = 0;
    // "quý khách", "chị Lan", but not "everyone, I …".
    let name = |i: usize, r: &std::ops::Range<usize>, w: &str| i > 0 && said[r.clone()].starts_with(char::is_uppercase) && !w.starts_with("i'") && w != "i" && said[list[i - 1].0.end..r.start].trim().is_empty();
    while list.get(i).is_some_and(|(r, w)| WHOM.contains(&w.as_str()) || name(i, r, w)) {
        i += 1;
    }
    let stop = i > 0 && list.get(i).is_none_or(|(r, _)| !said[list[i - 1].0.end..r.start].trim().is_empty());
    let joined = list.get(i).is_some_and(|(_, w)| JOINS.contains(&w.as_str()) || matches!(w.as_str(), "em" | "mình" | "tôi" | "bên" | "đã"));
    // "Xin lỗi bạn đã chờ lâu": there they are the ones who waited.
    if !stop && !joined {
        i = 0;
    }
    let mut last = "";
    while let Some((_, w)) = list.get(i).filter(|(_, w)| JOINS.contains(&w.as_str())) {
        last = w;
        i += 1;
    }
    let from = list.get(i).map_or(said.len(), |(r, _)| r.start);
    // A mark or a bracket in front of the word belongs to it.
    let from = said[..from].trim_end_matches(['`', '"', '“', '(', '[', '*']).len();
    let news = said[from..].trim();
    // "… vì sự chậm trễ này, đơn của anh đã giao rồi ạ."
    if let Some(r) = after_comma(news).filter(|_| courtesy(news.split([',', ':', '—', '–']).next().unwrap_or(""))) {
        return put(&r);
    }
    if news.is_empty() || courtesy(news) {
        return whole(rest);
    }
    // "Sorry for breaking the build." cannot be made a sentence by code.
    if matches!(last, "for" | "about") && list.get(i).is_some_and(|(_, w)| w.len() > 4 && w.ends_with("ing")) {
        return None;
    }
    if matches!(list.get(i).map(|(_, w)| w.as_str()), Some("nếu" | "if")) {
        return whole(rest);
    }
    // "… vì sự cố thanh toán sáng nay. Tiền đã được hoàn." is "Về sự cố thanh
    // toán sáng nay: tiền đã được hoàn."
    let about = match last {
        "for" | "about" => "About",
        "vì" | "về" | "do" if nameless(news.split([',', ':', '—', '–']).next().unwrap_or(news)) => "Về",
        _ => return put(news),
    };
    let about = if bare { about.to_string() } else { about.to_lowercase() };
    if after_comma(news).is_some() {
        return put(&format!("{about} {news}"));
    }
    if rest.is_empty() {
        return put(news);
    }
    let news = news.trim_end_matches(|c: char| !c.is_alphanumeric() && !matches!(c, ')' | '"' | '”' | '`' | '%'));
    let rest = if text[end..].starts_with('\n') || stands_alone(rest) { text[end..].to_string() } else { format!(" {}", lowered(rest)) };
    Some(format!("{kept}{about} {news}:{rest}"))
}

/// Whether what an apology is for is only a thing ("sự cố thanh toán sáng
/// nay", "những sai sót trong báo cáo"), not something that is said of one.
fn nameless(text: &str) -> bool {
    const THINGS: &[&str] = &["sự", "việc", "những", "các", "lỗi", "vấn", "nhầm", "sai", "thiếu", "một"];
    const SAID: &[&str] = &["đã", "bị", "không", "chưa", "đang", "được", "sẽ", "là", "có", "nên", "quá", "phải", "vẫn", "còn", "mới", "hết"];
    let list = words(text);
    list.first().is_some_and(|(_, w)| THINGS.contains(&w.as_str())) && !list.iter().any(|(_, w)| SAID.contains(&w.as_str()))
}

/// `text` without the empty words it opens with.
pub(super) fn without_opening(text: &str) -> String {
    let mut out = text.to_string();
    for _ in 0..5 {
        match cut(&out) {
            Some(t) if t != out => out = t,
            _ => break,
        }
    }
    out
}

/// How long the first sentence may get before the answer is shown all the same.
const WAIT: usize = 900;

/// [`without_opening`] of an answer that is still being written; `None` while
/// what comes next may change it.
pub(super) fn opened(text: &str) -> Option<String> {
    let mut out = text.to_string();
    for _ in 0..5 {
        if out.chars().count() > WAIT {
            return Some(without_opening(&out));
        }
        let list = words(&out);
        // The last word may still grow.
        let whole = out.ends_with(|c: char| !(c.is_alphanumeric() || matches!(c, '\'' | '’')));
        let skip = usize::from(list.first().is_some_and(|(_, w)| BEFORE.contains(&w.as_str())));
        let begins = |o: &&&str| {
            let o: Vec<String> = o.split(' ').map(listed).collect();
            let have = &list[skip.min(list.len())..];
            // One word behind it tells whether it is an opening at all.
            have.len() <= o.len() && have.iter().enumerate().all(|(k, (_, w))| if k + 1 == have.len() && !whole { o[k].starts_with(w.as_str()) } else { *w == o[k] })
        };
        let starting = list.len() <= skip || list.len() == 1 && !whole && BEFORE.iter().any(|b| listed(b).starts_with(list[0].1.as_str()));
        if starting || [APOLOGIES, DISCLAIMERS, REFUSALS].iter().flat_map(|l| l.iter()).any(|o| begins(&o)) {
            return None;
        }
        if find(&out).is_none() {
            return Some(out);
        }
        // Its sentence has to be complete, and the first word behind it.
        let done = sentences(&out).first().is_some_and(|r| {
            let rest = &out[r.end..];
            rest.starts_with(char::is_whitespace) && rest.find(char::is_alphanumeric).is_some_and(|i| rest[i..].contains(|c: char| !c.is_alphanumeric()))
        });
        if !done {
            return None;
        }
        match cut(&out) {
            Some(t) if t != out => out = t,
            _ => return Some(out),
        }
    }
    Some(out)
}

/// With a capital letter in front, unless it begins with a name of a file or
/// a program (`config.json`, "main.rs").
pub(super) fn capital(t: &str) -> String {
    if t.split_whitespace().next().is_some_and(|w| w.trim_end_matches(|c: char| !c.is_alphanumeric()).contains(['.', '_', '/', '\\'])) {
        return t.to_string();
    }
    let at = t.find(|c: char| c.is_alphanumeric()).filter(|i| t[..*i].chars().all(|c| matches!(c, '*' | '_' | '"' | '“' | '('))).unwrap_or(0);
    let mut c = t[at..].chars();
    match c.next() {
        Some(f) => t[..at].chars().chain(f.to_uppercase()).chain(c).collect(),
        None => t.to_string(),
    }
}

// ----------------------------------------------------- what the owner wants

/// Words that begin a sentence only by chance: small behind "Dạ, ".
fn small_word(w: &str) -> bool {
    const W: &[&str] = &[
        "mình", "tôi", "em", "anh", "chị", "bạn", "đã", "để", "giá", "có", "không", "được", "vâng", "hiện", "bên", "hàng", "sản", "theo", "nếu", "khi", "các", "những", "tổng", "đây", "tệp", "file", "ở", "trong", "với", "cả", "xong", "chào", "hóa", "thuế", "áo", "quần", "mẫu", "đơn", "gói", "shop",
        "còn", "phí", "size", "tiền", "hệ", "trang", "máy", "số", "phần", "việc", "lỗi", "tất", "mọi", "một", "bây", "sẽ", "đang", "chưa", "vẫn", "chúng", "từ", "sau", "trước", "the", "this", "that", "your", "it", "we", "there", "here", "yes", "no", "done", "all",
    ];
    W.contains(&w)
}

/// The greeting `text` begins with: its words, and where it ends.
fn greeting(text: &str) -> Option<usize> {
    const G: &[&str] = &["xin chào", "kính chào", "chào", "hello", "hi", "hey", "good morning", "good afternoon", "good evening", "dear"];
    let list = words(&text[..text.char_indices().nth(60).map_or(text.len(), |(i, _)| i)]);
    let n = G.iter().filter(|g| g.split(' ').enumerate().all(|(k, w)| list.get(k).is_some_and(|(_, x)| *x == listed(w)))).map(|g| g.split(' ').count()).max()?;
    Some(list[n - 1].0.end)
}

/// `text` opening with `phrase`. A greeting takes the place of the one that
/// is there: nobody greets twice.
pub(super) fn begin_with(text: &str, phrase: &str) -> String {
    let phrase = phrase.trim();
    let body = text.trim_start();
    if let (Some(own), Some(there)) = (greeting(phrase), greeting(body)) {
        let said = phrase.trim_end_matches(|c: char| !c.is_alphanumeric());
        // "Chào anh Nam!" under "Xin chào!" is "Xin chào anh Nam!".
        if said.len() <= own {
            return format!("{said}{}", &body[there..]);
        }
        let end = body[there..].char_indices().find(|(_, c)| matches!(c, ',' | '.' | '!' | '?' | '\n')).map(|(i, c)| (there + i, c));
        if let Some((at, c)) = end.filter(|(at, _)| body[..*at].split_whitespace().count() <= 8) {
            let closed = phrase.ends_with(|c: char| !c.is_alphanumeric() && !matches!(c, ')' | ']' | '}' | '>' | '"' | '”'));
            let rest = &body[at + if c == '\n' { 0 } else { c.len_utf8() }..];
            if closed && phrase.ends_with(['.', '!', '?']) {
                // "Kính chào quý khách! Áo này còn …"
                let words = rest.trim_start_matches(' ');
                return format!("{phrase}{}{}", &rest[..rest.len() - words.len()], capital(words));
            }
            return format!("{phrase}{}{rest}", if closed || c == '\n' { String::new() } else { c.to_string() });
        }
    }
    // Above a heading, a list or a table it stands alone.
    if stands_alone(body) || phrase.split_whitespace().count() > 6 {
        return format!("{phrase}\n\n{body}");
    }
    if phrase.ends_with(['.', '!', '?', ':', ',', ';', '…']) {
        return format!("{phrase} {}", if phrase.ends_with([',', ';', ':']) { lowered(body) } else { body.to_string() });
    }
    format!("{phrase}, {}", lowered(body))
}

/// Whether `text` begins with a heading, a list, a table or code: nothing goes
/// on the same line in front of it.
fn stands_alone(text: &str) -> bool {
    text.starts_with(['#', '|', '>', '{']) || ["```", "~~~", "---"].iter().any(|m| text.starts_with(m)) || item_mark(text).is_some()
}

fn lowered(body: &str) -> String {
    let first = body.split_whitespace().next().unwrap_or("");
    if !small_word(&listed(first.trim_end_matches([',', '.', '!', ':']))) {
        return body.to_string();
    }
    let mut c = body.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or_default()
}

/// Whether `text` opens with `phrase`, as people read it: the marks between
/// the words do not count, and "anh/chị" is either.
pub(super) fn starts(text: &str, phrase: &str) -> bool {
    let list = |t: &str| -> Vec<String> { comparable(t).into_iter().collect::<String>().split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string()).filter(|w| !w.is_empty()).collect() };
    let want = list(phrase);
    let head = &text[..text.char_indices().nth(phrase.chars().count() * 2 + 200).map_or(text.len(), |(i, _)| i)];
    let have = list(head);
    !want.is_empty() && want.iter().enumerate().all(|(i, w)| have.get(i).is_some_and(|h| h == w || w.contains('/') && w.split('/').any(|a| a == h)))
}

/// `text` without the words it opens with and must not: "Sure! Here is …",
/// "Certainly, here is …", "Sure thing! Here is …". `None` where that would
/// leave half a sentence; `whole`: then the first sentence goes.
pub(super) fn without_start(text: &str, phrase: &str, whole: bool) -> Option<String> {
    let said = |w: &&str| w.contains(char::is_alphanumeric);
    let n = phrase.split_whitespace().filter(said).count();
    let place = |w: &str| w.as_ptr() as usize - text.as_ptr() as usize;
    let list: Vec<&str> = text.split_whitespace().filter(said).take(n + 60).collect();
    let last = list.get(n.checked_sub(1)?)?;
    let end = place(last) + last.char_indices().rfind(|(_, c)| c.is_alphanumeric()).map_or(last.len(), |(i, c)| i + c.len_utf8());
    let bold = text[..place(list[0]) + list[0].find(char::is_alphanumeric)?].ends_with("**");
    let rest = |t: &str| -> Option<String> {
        let t = t.trim_start();
        let t = if bold { t.strip_prefix("**").unwrap_or(t).trim_start() } else { t };
        t.contains(char::is_alphanumeric).then(|| capital(t))
    };
    const STOPS: [char; 9] = [',', '.', '!', ':', ';', '…', '–', '—', '~'];
    let behind = text[end..].trim_start_matches([' ', '"', '”', '’', '\'']);
    let behind = if bold { behind.strip_prefix("**").unwrap_or(behind) } else { behind };
    if behind.starts_with(STOPS) || behind.starts_with(['\n', '\r']) || behind.starts_with("- ") {
        return rest(behind.strip_prefix("- ").unwrap_or(behind).trim_start_matches(STOPS));
    }
    let stop = text[end..].char_indices().find(|(_, c)| matches!(c, '.' | '!' | '?' | '\n')).map(|(i, c)| end + i + c.len_utf8())?;
    (whole || list.iter().filter(|w| place(w) >= end && place(w) < stop).count() <= 3).then(|| rest(&text[stop..])).flatten()
}

/// `text` without its last sentence, which ends with words none may end with.
pub(super) fn without_end(text: &str) -> Option<String> {
    let body = text.trim_end_matches(|c: char| !c.is_alphanumeric());
    let from = body.char_indices().rev().find(|(i, c)| *c == '\n' || matches!(c, '.' | '!' | '?' | '…') && body[i + c.len_utf8()..].starts_with(char::is_whitespace)).map(|(i, c)| i + c.len_utf8())?;
    let kept = body[..from].trim_end();
    kept.contains(char::is_alphanumeric).then(|| kept.to_string())
}

/// Words that open the last lines and are not all of them: "Nguồn:", "Lưu ý:".
pub(super) fn is_label(phrase: &str) -> bool {
    const LABELS: &[&str] = &[
        "nguồn", "nguồn tham khảo", "tham khảo", "tài liệu tham khảo", "căn cứ", "căn cứ pháp lý", "cơ sở pháp lý", "source", "sources", "reference", "references", "lưu ý", "ghi chú", "note", "notes", "liên hệ", "contact", "hotline",
    ];
    let t = phrase.trim();
    t.ends_with(':') || LABELS.contains(&t.to_lowercase().as_str())
}

/// Whether one of the last paragraphs holds the label with something behind it.
pub(super) fn closes_with(text: &str, label: &str) -> bool {
    let low = |t: &str| comparable(t).into_iter().collect::<String>().to_lowercase();
    let want = low(label.trim().trim_end_matches(':'));
    let parts: Vec<&str> = text.split("\n\n").filter(|p| p.contains(char::is_alphanumeric)).collect();
    // (It may stand on a line of its own, above a list.)
    parts.iter().enumerate().rev().take(3).any(|(i, p)| {
        let p = low(p);
        p.rfind(&want).is_some_and(|at| p[at + want.len()..].contains(char::is_alphanumeric) || i + 1 < parts.len())
    })
}

/// Whether `phrase` closes `text`, other closing lines behind it aside.
pub(super) fn ends(text: &str, phrase: &str, closings: &[String]) -> bool {
    let bare = |t: &[char]| -> Vec<char> { t[..t.iter().rposition(|c| c.is_alphanumeric()).map_or(0, |i| i + 1)].to_vec() };
    let want = bare(&comparable(phrase));
    if want.is_empty() {
        return true;
    }
    let others: Vec<Vec<char>> = closings.iter().map(|c| bare(&comparable(c))).filter(|c| !c.is_empty() && *c != want).collect();
    let closes = |t: &[char], end: &[char]| t.ends_with(end) && !t.len().checked_sub(end.len() + 1).is_some_and(|i| t[i].is_alphanumeric());
    let mut t = bare(&comparable(text));
    for _ in 0..=others.len() {
        if closes(&t, &want) {
            return true;
        }
        match others.iter().find(|o| closes(&t, o)) {
            Some(o) => t = bare(&t[..t.len() - o.len()]),
            None => return false,
        }
    }
    false
}
