//! Answers against the rules, in code and without a model.
//!
//! What code can put right it puts right, without a word about it ([`mend`]):
//! emoji, long dashes and Markdown go, a line every answer must hold is added,
//! an empty apology is cut, the JSON is taken out of the words around it, and
//! of an answer that is too long the courtesies at its end go. What it cannot
//! ([`judge`]: a forbidden phrase, the wrong language, more to say than fits)
//! goes back to the model for a rewrite, and what is still wrong after that is
//! forced ([`forced`]): what holds forbidden words is taken out, a text that is
//! too long is cut. Mending leaves code, tables, figures and what a sentence
//! says as they are, and cutting never leaves half of something. Finished work
//! is not thrown away for its form where the user sits in front of it; a
//! customer in a chat channel gets no answer in the wrong language.
//!
//! Answers are shown while they are written ([`show`]): a filter holds back
//! only as much as a forbidden phrase could need, so no part of one is ever on
//! screen.

use std::cell::OnceCell;

use serde_json::Value;

use super::checks::{At, Check, Item, Lang, Place, Unit};
use super::text::{self, comparable, mentions, occurrences, one_word, speaks_of, Edges, Wanted};
use super::{Kind, Rule, Violation};

mod blocks;
mod language;
mod opening;
mod percent;
mod stream;
#[cfg(test)]
#[path = "answers_tests.rs"]
mod tests;

pub(super) use percent::percent_over;
pub use stream::{show, Filter, Show};

/// Where a text of the model is going to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spot {
    /// An answer, or a report that is sent out.
    Answer,
    /// Words next to tool calls, a title, a report nobody asked for: only what
    /// must never be written counts.
    Aside,
}

/// What an answer is an answer to.
#[derive(Debug, Clone, Copy, Default)]
pub struct Asked<'a> {
    /// The newest message of the user.
    pub now: &'a str,
    /// The ones before it, the newest first: "ngắn hơn giúp mình" goes on with
    /// what they asked for.
    pub before: &'a [String],
    /// Somebody in a chat channel reads it: what is sent there stays, and no
    /// notice comes with it.
    pub outside: bool,
}

impl<'a> From<&'a str> for Asked<'a> {
    fn from(now: &'a str) -> Self {
        Self { now, ..Default::default() }
    }
}

impl<'a> From<&'a String> for Asked<'a> {
    fn from(now: &'a String) -> Self {
        Self::from(now.as_str())
    }
}

impl<'a> Asked<'a> {
    /// The newest message, and those before it as long as `on` says of each
    /// newer one that it goes on from the last.
    fn back(&self, on: fn(&str) -> bool) -> impl Iterator<Item = &'a str> {
        let mut newer: Option<&'a str> = None;
        std::iter::once(self.now).chain(self.before.iter().map(String::as_str)).take_while(move |m| newer.replace(m).is_none_or(on))
    }

    /// Everything the user has said about what they want now.
    fn talk(&self) -> impl Iterator<Item = &'a str> {
        self.back(language::goes_on)
    }

    /// Whether what a rule forbids "trừ khi tôi yêu cầu" was asked for before,
    /// and the newest message goes on with that: "vui hơn chút" after "có emoji
    /// nhé", not "bỏ emoji đi". Only in the owner's own words: `heard` is what
    /// he said last ([`Rule::hear`]), and what he asks for in that very message
    /// is no item of the rule any more.
    fn lifts(&self, check: &Check, heard: &str) -> bool {
        // "Khách viết tiếng Anh thì trả lời bằng tiếng Anh": whoever writes.
        match check {
            Check::Answer(l) => return self.talk().find_map(|m| language::written_in(m, *l)) == Some(false),
            Check::NotIn(l) => return self.talk().find_map(|m| language::written_in(m, *l)) == Some(true),
            _ => {}
        }
        !self.outside && self.now == heard && self.talk().find_map(|m| super::actions::wants(m, check)) == Some(true)
    }
}

/// A check of an answer with the rule it belongs to.
struct Held {
    rule: String,
    item: Item,
    /// It holds whatever the answer says.
    decided: bool,
    /// How little it is meant for: for a topic, for one kind of chat, for all.
    narrow: u8,
}

/// What an answer can have only one of: a language, an opening, a form.
fn single(check: &Check) -> Option<u8> {
    match check {
        Check::Answer(_) => Some(0),
        Check::Need { at: At::Start, .. } => Some(1),
        Check::Format("json" | "code" | "markdown") => Some(2),
        _ => None,
    }
}

/// The rules that never hold because one higher up, for the same answers, says
/// something else: their places, and the other one's.
pub(super) fn outdone(rules: &[Rule]) -> Vec<(usize, usize)> {
    let said: Vec<(usize, u8, Item)> = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().filter(|it| it.globs.is_empty() && !matches!(it.place, Place::Files | Place::Commits)).filter_map(move |it| single(&it.check).map(|k| (i, k, it)))).collect();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (n, (j, k, it)) in said.iter().enumerate() {
        let over = said[..n].iter().find(|(i, l, other)| i != j && l == k && other.check != it.check && other.when == it.when && rules[*i].scope == rules[*j].scope);
        if let Some((i, ..)) = over.filter(|_| out.iter().all(|(a, _)| a != j)) {
            out.push((*j, *i));
        }
    }
    out
}

/// Of lines that cannot be true at once (two languages, two openings, two
/// forms) one holds: the one that is meant for less, "Khi: thuế" before "Áp
/// dụng: kênh chat" before one for everything, else the one higher up.
fn settle(list: &mut Vec<Held>, decided: bool) {
    let kind = |h: &Held| single(&h.item.check).filter(|_| h.decided || !decided);
    for k in 0..3 {
        let its = list.iter().enumerate().filter(|(_, h)| kind(h) == Some(k));
        let Some((_, best)) = its.max_by(|(i, a), (j, b)| a.narrow.cmp(&b.narrow).then(j.cmp(i))) else { continue };
        // (A rule may name several openings itself.)
        let (rule, check) = (best.rule.clone(), best.item.check.clone());
        list.retain(|h| kind(h) != Some(k) || h.rule == rule && (k == 1 || h.item.check == check) || h.item.check == check);
    }
}

/// The checks of `rules` that look at an answer to `asked`. With `text`, only
/// those that hold for it; without, also those the answer may still bring up.
fn held(rules: &[Rule], asked: &Asked, text: Option<&str>, spot: Spot) -> Vec<Held> {
    // Read once, and only when a rule asks for it.
    let (about, read): (OnceCell<Vec<Vec<char>>>, OnceCell<Vec<char>>) = Default::default();
    let mut out = Vec::new();
    for (i, r) in rules.iter().enumerate() {
        for item in r.items() {
            let about_files = !item.globs.is_empty() || matches!(item.place, Place::Files | Place::Commits);
            if !item.check.is_answer() || about_files || spot == Spot::Aside && !matches!(item.check, Check::Phrase(_) | Check::NoEmoji | Check::NoMarkdown | Check::Percent { .. } | Check::Secret) {
                continue;
            }
            if item.spared && asked.lifts(&item.check, &r.heard.words) {
                continue;
            }
            let when: Vec<Vec<char>> = item.when.iter().map(|w| comparable(w)).collect();
            let decided = when.is_empty() || {
                let about = about.get_or_init(|| asked.back(language::refines).map(comparable).collect());
                when.iter().any(|w| about.iter().any(|m| speaks_of(m, w)))
            };
            let on = decided || !item.asked && text.is_none_or(|t| when.iter().any(|w| speaks_of(read.get_or_init(|| comparable(t)), w)));
            if on {
                let narrow = 2 * u8::from(!item.when.is_empty()) + u8::from(r.scope != "all" && !r.scope.is_empty());
                out.push(Held { rule: r.label(i + 1), item, decided, narrow });
            }
        }
    }
    // (What the answer may still bring up is not known to hold.)
    settle(&mut out, text.is_none());
    out
}

fn wrong(h: &Held, kind: Kind, quote: &str, problem: String, fix: String) -> Violation {
    Violation { rule: h.rule.clone(), quote: quote.trim().to_string(), problem, fix, said: h.item.line.clone(), kind }
}

fn has(list: &[Held], f: impl Fn(&Check) -> bool) -> bool {
    list.iter().any(|h| f(&h.item.check))
}

fn wants_json(list: &[Held]) -> bool {
    has(list, |c| matches!(c, Check::Format("json")))
}

// ------------------------------------------------------- what has to be there

/// A phrase that can stand as a line of its own ("Hotline: 1900 1234").
fn whole_line(phrase: &str) -> bool {
    phrase.split_whitespace().count() >= 3 || phrase.trim_end().ends_with(['.', '!', '?', ':']) || phrase.chars().any(|c| c.is_ascii_digit())
}

/// What has to stand in an answer.
fn needed(list: &[Held]) -> impl Iterator<Item = (&str, At)> {
    list.iter().filter_map(|h| if let Check::Need { text, at } = &h.item.check { Some((text.as_str(), *at)) } else { None })
}

/// The lines that may stand at the end one behind the other.
fn closings(list: &[Held]) -> Vec<String> {
    needed(list).filter(|(t, at)| *at == At::End || *at == At::Any && whole_line(t)).map(|(t, _)| t.to_string()).collect()
}

/// `text` with everything the rules want in it.
fn with_needed(text: &str, list: &[Held]) -> String {
    if wants_json(list) {
        return text.to_string();
    }
    let closings = closings(list);
    let mut out = text.to_string();
    for (want, at) in needed(list) {
        let there = match at {
            At::Start => opening::starts(&out, want),
            // "Nguồn:" with nothing behind it helps nobody: that is for the
            // model to write.
            _ if opening::is_label(want) => true,
            At::End => opening::ends(&out, want, &closings),
            At::Any => !whole_line(want) || mentions(&out, want),
        };
        if !there {
            out = if at == At::Start { opening::begin_with(&out, want) } else { format!("{}\n\n{want}", out.trim_end()) };
        }
    }
    out
}

/// `text` without the sentences the owner wants in it: they are in their own
/// words, whatever another rule says.
fn without_needed(text: &str, list: &[Held]) -> String {
    needed(list).map(|(t, _)| t.trim()).filter(|t| t.contains(' ')).fold(text.to_string(), |s, t| s.replace(t, " "))
}

// ------------------------------------------------------------- how long it is

/// `Định dạng: ngắn gọn`.
const CONCISE: usize = 2_500;

/// How long an answer may be.
struct Limit {
    n: usize,
    unit: Unit,
    /// Code counts too.
    code: bool,
}

impl Limit {
    fn length(&self, text: &str) -> usize {
        blocks::length(text, self.unit, self.code)
    }
}

/// The limit a check sets. What has to stand in every answer fits into it all
/// the same, with a little of the answer.
fn limit(h: &Held, list: &[Held]) -> Option<Limit> {
    let l = match h.item.check {
        Check::Max { n, unit } => Limit { n, unit, code: !leaves_code_out(&h.item.line) },
        Check::Format("concise") => Limit { n: CONCISE, unit: Unit::Characters, code: false },
        _ => return None,
    };
    let own: usize = needed(list).filter(|(t, at)| *at != At::Start || whole_line(t)).map(|(t, _)| l.length(t)).sum();
    Some(Limit { n: l.n.max(own + 1), ..l })
}

/// "… tối đa 5 dòng, không tính code", "(not counting code)".
fn leaves_code_out(rule: &str) -> bool {
    const CODE: &[&str] = &["code", "mã", "mã nguồn", "khối lệnh", "đoạn lệnh"];
    const OUT: &[&str] = &["không tính", "không kể", "không đếm", "không bao gồm", "chưa kể", "không giới hạn", "ngoại trừ", "trừ", "ngoài", "not counting", "without counting", "not including", "excluding", "except", "apart from", "not count", "doesn't count", "don't count", "no limit", "aside"];
    CODE.iter().any(|w| mentions(rule, w)) && OUT.iter().any(|w| mentions(rule, w))
}

fn unit_name(unit: Unit) -> &'static str {
    match unit {
        Unit::Sentences => "sentences",
        Unit::Words => "words",
        Unit::Characters => "characters",
        Unit::Lines => "lines",
        Unit::Paragraphs => "paragraphs",
    }
}

/// What may go of an answer that is too long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goes {
    /// "Cần gì anh cứ nhắn em nhé.": nobody misses it.
    Courtesy,
    /// Any sentence at its end.
    Sentences,
    /// Whole lists, tables and pieces of code, too.
    Anything,
}

/// `text` within the limits, with room for what is added to it later. Where more
/// than courtesies go, somebody in a channel sees that something is missing.
fn fitted(text: &str, list: &[Held], goes: Goes, outside: bool) -> String {
    let mut out = text.to_string();
    if wants_json(list) {
        return out;
    }
    for l in list.iter().filter_map(|h| limit(h, list)) {
        let whole = |t: &str| l.length(&with_needed(t, list));
        if whole(&out) <= l.n {
            continue;
        }
        let mut room = l.n;
        loop {
            let c = blocks::shorten(&out, room, l.unit, l.code);
            // (Of plain sentences what is left is the beginning of the text.)
            let light = c.plain && out.get(c.text.len()..).is_some_and(blocks::is_courtesy);
            let may = match goes {
                Goes::Courtesy => light,
                Goes::Sentences => c.plain,
                Goes::Anything => true,
            };
            if !may {
                break;
            }
            // Behind a table or code on a line of its own.
            let more = match blocks::ends_in_words(&c.text) {
                _ if !outside || light || c.over || c.text.ends_with('…') => "",
                true => " …",
                false => "\n\n…",
            };
            let t = format!("{}{more}", c.text);
            let over = whole(&t).saturating_sub(l.n);
            if over == 0 || c.over || room == 1 {
                out = t;
                break;
            }
            room = room.saturating_sub(over).max(1);
        }
    }
    out
}

// ------------------------------------------------------------------- mending

/// The one JSON value in `text`, without the words and the fence around it.
fn json_in(text: &str) -> Option<String> {
    let t = text.trim();
    if serde_json::from_str::<Value>(t).is_ok() {
        return Some(t.to_string());
    }
    let mut found: Vec<&str> = Vec::new();
    let mut at = 0;
    while let Some(i) = t[at..].find(['{', '[']) {
        let from = at + i;
        let mut values = serde_json::Deserializer::from_str(&t[from..]).into_iter::<Value>();
        match values.next() {
            Some(Ok(v)) if v.is_object() || v.is_array() => {
                let end = from + values.byte_offset();
                found.push(&t[from..end]);
                at = end;
            }
            _ => at = from + 1,
        }
    }
    match found[..] {
        [one] => Some(one.trim().to_string()),
        _ => None,
    }
}

/// `text` with what code puts right about its words: the opening, emoji and
/// long dashes. Its Markdown stays, so that one can still see what it is made
/// of.
fn cleaned(text: &str, list: &[Held]) -> String {
    let mut out = match wants_json(list).then(|| json_in(text)).flatten() {
        Some(j) => j,
        None if has(list, |c| matches!(c, Check::Format("direct"))) => opening::without_opening(text),
        None => text.to_string(),
    };
    let want = Wanted {
        no_emoji: has(list, |c| matches!(c, Check::NoEmoji)),
        no_dash: has(list, |c| matches!(c, Check::Phrase(p) if p.trim() == "—")),
        bare_code: has(list, |c| matches!(c, Check::NoMarkdown)),
        plain: false,
    };
    if has(list, |c| matches!(c, Check::Secret)) {
        out = without_secrets("", &out);
    }
    if !want.nothing() {
        out = text::tidied(&out, want);
    }
    // An answer that is one picture is none without it.
    without_ends(if out.trim().is_empty() { text.to_string() } else { out }, list, false)
}

/// Whether `text` begins or ends with words `check` does not want there.
fn at_an_end(text: &str, check: &Check, closings: &[String]) -> bool {
    match check {
        Check::NotAt { text: x, at: At::End } => opening::ends(text, x, closings),
        Check::NotAt { text: x, .. } => opening::starts(text, x),
        _ => false,
    }
}

/// `text` without the words no answer may begin or end with, where whole
/// sentences are left without them (`whole`: in any case).
fn without_ends(mut text: String, list: &[Held], whole: bool) -> String {
    if wants_json(list) {
        return text;
    }
    for _ in 0..4 {
        let cut = list.iter().filter(|h| at_an_end(&text, &h.item.check, &[])).find_map(|h| match &h.item.check {
            Check::NotAt { at: At::End, .. } => opening::without_end(&text),
            Check::NotAt { text: x, .. } => opening::without_start(&text, x, whole),
            _ => None,
        });
        match cut {
            Some(t) => text = t,
            None => break,
        }
    }
    text
}

/// `text` with every key and password in it hidden. `before`: what stands above
/// it, for "Mật khẩu:" may name what comes in the next line.
fn without_secrets(before: &str, text: &str) -> String {
    let all = format!("{before}{text}");
    let mut out = String::with_capacity(text.len());
    let mut at = before.len();
    for (a, b, _) in crate::tools::redact::secrets(&all) {
        if b > at {
            out.push_str(&all[at..a.max(at)]);
            out.push_str(&say!("[hidden]", "[đã ẩn]"));
            at = b;
        }
    }
    out.push_str(&all[at..]);
    out
}

/// `text` as it was let through while it came, with what only the whole of it shows
/// to be a key or a password hidden, too.
pub fn hiding<'a>(text: &str, rules: &[Rule], asked: impl Into<Asked<'a>>, spot: Spot) -> String {
    let list = held(rules, &asked.into(), Some(text), spot);
    if has(&list, |c| matches!(c, Check::Secret)) { without_secrets("", text) } else { text.to_string() }
}

/// ... and with the rest: as plain text where a rule wants that, and with what
/// every answer must hold.
fn finished(text: &str, list: &[Held]) -> String {
    let plain = has(list, |c| matches!(c, Check::NoMarkdown)) && !wants_json(list);
    let out = if plain { text::tidied(text, Wanted { plain, ..Default::default() }) } else { text.to_string() };
    // Nothing but a rule across the page: that is no answer.
    if out.trim().is_empty() { text.to_string() } else { with_needed(&out, list) }
}

/// An answer as code leaves it, and what it still breaks.
pub struct Judged {
    pub text: String,
    pub wrong: Vec<Violation>,
}

/// Puts an answer right and looks at what code cannot put right.
pub fn judge<'a>(text: &str, rules: &[Rule], asked: impl Into<Asked<'a>>, spot: Spot) -> Judged {
    let asked = asked.into();
    let list = held(rules, &asked, Some(text), spot);
    if list.is_empty() || text.trim().is_empty() {
        return Judged { text: text.to_string(), wrong: Vec::new() };
    }
    // (What failed often stands last: a sentence that says something is not cut
    // without a word, the model says it shorter.)
    let fit = fitted(&cleaned(text, &list), &list, Goes::Courtesy, asked.outside);
    let text = finished(&fit, &list);
    // Judged while its Markdown still tells code from words.
    let wrong = problems(&with_needed(&fit, &list), &list, &asked);
    Judged { text, wrong }
}

/// `text` with everything put right that code can put right, for a text nobody
/// writes again: of one that is too long the last sentences go.
pub fn mend<'a>(text: &str, rules: &[Rule], asked: impl Into<Asked<'a>>, spot: Spot) -> String {
    let asked = asked.into();
    let list = held(rules, &asked, Some(text), spot);
    if list.is_empty() || text.trim().is_empty() {
        return text.to_string();
    }
    finished(&fitted(&cleaned(text, &list), &list, Goes::Sentences, asked.outside), &list)
}

// ------------------------------------------------------------------- judging

/// What `text` still breaks. Markdown is not looked for: [`mend`] has made
/// plain text of it, and code without its fence would be taken for some.
pub fn broken<'a>(text: &str, rules: &[Rule], asked: impl Into<Asked<'a>>, spot: Spot) -> Vec<Violation> {
    let asked = asked.into();
    problems(text, &held(rules, &asked, Some(text), spot), &asked)
}

/// Whether `text` uses a phrase, both as people read them. A word that
/// programs use too ("ok" in `res.ok`) is not looked for in code.
fn uses(read: &[char], text: &str, phrase: &str) -> bool {
    let want = comparable(phrase);
    occurrences(read, &want, Edges::Words) > 0 && (!one_word(phrase) || occurrences(&comparable(&text::all_said(text)), &want, Edges::Words) > 0)
}

/// Words that must never be: phrases and discounts. What the owner wants in
/// every answer is none of them.
fn bad_words(text: &str, list: &[Held], asked: &Asked) -> Vec<Violation> {
    let text = &without_needed(text, list);
    let read = comparable(text);
    let mut out = Vec::new();
    for h in list {
        match &h.item.check {
            // Put right by code; in code it stays.
            Check::Phrase(p) if p.trim() == "—" => {
                if text::words_only(text).contains('—') {
                    out.push(wrong(h, Kind::Form, "—", "holds a long dash".into(), "write a comma or a plain hyphen instead".into()));
                }
            }
            Check::Phrase(p) if uses(&read, text, p) => {
                out.push(wrong(h, Kind::Words, p, "uses a phrase this rule forbids".into(), "leave the phrase out entirely, also in a refusal or a quotation".into()));
            }
            Check::Secret if !crate::tools::redact::secrets(text).is_empty() => {
                out.push(wrong(h, Kind::Words, "", "tells a key, token or password".into(), "leave it out and say where it is kept".into()));
            }
            Check::Percent { n, topics } => {
                if let Some(q) = percent::read_by(text, asked, *n, topics) {
                    out.push(wrong(h, Kind::Words, &q, format!("names more than the {n} % this rule allows"), format!("offer at most {n} %")));
                }
            }
            _ => {}
        }
    }
    out
}

fn problems(text: &str, list: &[Held], asked: &Asked) -> Vec<Violation> {
    if list.is_empty() {
        return Vec::new();
    }
    let mut out = bad_words(text, list, asked);
    let (closings, json) = (closings(list), wants_json(list));
    let own = without_needed(text, list);
    for h in list {
        match &h.item.check {
            Check::Need { text: want, at } if !json => {
                let (there, place) = match at {
                    At::Start => (opening::starts(text, want), " at its beginning"),
                    At::End if opening::is_label(want) => (opening::ends(text, want, &closings) || opening::closes_with(text, want), " at its end, followed by what it announces"),
                    At::End => (opening::ends(text, want, &closings), " at its end"),
                    At::Any => (mentions(text, want), ""),
                };
                if !there {
                    out.push(wrong(h, Kind::Missing, want, "leaves out a phrase this rule requires".into(), format!("include \"{want}\" verbatim in the reply{place}")));
                }
            }
            Check::NotAt { text: x, at } if !json && at_an_end(text, &h.item.check, &closings) => {
                let (does, fix) = if *at == At::End { ("ends", "end with the last thing the reader needs") } else { ("begins", "begin with the answer itself") };
                out.push(wrong(h, Kind::Words, x, format!("{does} with words this rule forbids there"), fix.into()));
            }
            Check::NotIn(lang) => {
                let said = if json { said_in_json(text) } else { own.clone() };
                if let Some(w) = language::Judge::never(asked, *lang).wrong(&said) {
                    let (name, other) = if *lang == Lang::Vietnamese { ("Vietnamese", "English") } else { ("English", "Vietnamese") };
                    out.push(wrong(h, Kind::Form, &w.quote, format!("is written in {name}, which this rule forbids"), format!("write the whole reply in {other}, or in the user's language when that is neither; code, commands and names stay as they are")))
                }
            }
            Check::Answer(lang) => {
                let said = if json { said_in_json(text) } else { own.clone() };
                if let Some(w) = language::Judge::new(asked, *lang).wrong(&said) {
                    let name = if *lang == Lang::Vietnamese { "Vietnamese" } else { "English" };
                    out.push(wrong(h, Kind::Form, &w.quote, format!("is not written in {name} as this rule requires"), format!("write the whole reply in {name}; code, commands and names stay as they are")));
                }
            }
            Check::Max { unit, .. } if !json => {
                let l = limit(h, list).expect("a limit");
                let len = l.length(text);
                if len > l.n {
                    let unit = unit_name(*unit);
                    out.push(wrong(h, Kind::Long, "", format!("has {len} {unit}, more than the {n} this rule allows", n = l.n), format!("say it in at most {} {unit}, the most important first; what failed, what is missing and what is still to be done is part of that", l.n)));
                }
            }
            Check::NoEmoji => {
                if let Some(c) = text::first_emoji(&text::words_only(&own)) {
                    out.push(wrong(h, Kind::Form, &c.to_string(), "holds an emoji".into(), "leave out every emoji".into()));
                }
            }
            Check::Format(f) => {
                if let Some((quote, problem, fix)) = format_problem(text, f) {
                    let kind = if *f == "concise" { Kind::Long } else { Kind::Form };
                    out.push(wrong(h, kind, &quote, problem, fix.into()));
                }
            }
            _ => {}
        }
    }
    out
}

fn format_problem(reply: &str, format: &str) -> Option<(String, String, &'static str)> {
    let none = String::new;
    match format {
        "json" => as_json(reply).is_none().then(|| (none(), "is not valid JSON as this rule requires".into(), "output valid JSON only (optionally inside a single ```json code fence)")),
        "code" => (reply.matches("```").count() < 2).then(|| (none(), "does not contain a fenced code block as this rule requires".into(), "include code inside a ``` ... ``` fenced code block")),
        "markdown" => (reply.trim().chars().count() >= 80 && text::first_markdown(reply).is_none())
            .then(|| (none(), "lacks Markdown structure (heading, list, table, or code block) as this rule requires".into(), "structure the reply with Markdown headings, lists, a table, or code blocks")),
        "concise" => {
            let len = blocks::length(reply, Unit::Characters, false);
            (len > CONCISE).then(|| (none(), format!("exceeds the concise limit ({len} chars; max {CONCISE})"), "shorten the reply to 2500 characters or fewer while keeping key facts"))
        }
        "direct" => opening::empty_opening(reply).map(|o| (o, "opens with an apology, AI disclaimer, or lecturing phrase".into(), "remove the disclaimer/apology opener and execute the request directly")),
        _ => None,
    }
}

/// The JSON value `text` is, with or without a fence around it.
fn as_json(text: &str) -> Option<Value> {
    let t = text.trim();
    let inner = t.strip_prefix("```").and_then(|r| r.split_once('\n')).filter(|(tag, _)| matches!(tag.trim().to_ascii_lowercase().as_str(), "" | "json")).and_then(|(_, body)| body.trim_end().strip_suffix("```"));
    serde_json::from_str(inner.map_or(t, str::trim)).ok()
}

/// The sentences in a JSON answer: its keys and short values are for programs.
fn said_in_json(text: &str) -> String {
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::String(s) if s.split_whitespace().count() >= 3 => {
                out.push_str(s);
                out.push('\n');
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            Value::Object(o) => o.values().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    if let Some(v) = as_json(text) {
        walk(&v, &mut out);
    }
    out
}

// ------------------------------------------------------------------- forcing

/// What is shown when the rewrites are used up.
pub struct Forced {
    /// `None`: nothing of the answer may be shown.
    pub text: Option<String>,
    /// What code could not put right (a form or a language), for the user.
    pub left: Vec<Violation>,
    /// Something was taken out or cut.
    pub shortened: bool,
}

/// Letters an answer must have left to say anything.
const LEFT: usize = 20;

/// Forces an answer into the rules: what holds forbidden words goes, with what
/// hangs on it; a missing phrase is added; what is too long is cut. `text` is
/// the answer as the model wrote it.
pub fn forced<'a>(text: &str, rules: &[Rule], asked: impl Into<Asked<'a>>) -> Forced {
    let asked = asked.into();
    let list = held(rules, &asked, Some(text), Spot::Answer);
    let mut out = without_ends(cleaned(text, &list), &list, true);
    let mut shortened = false;
    if !wants_json(&list) && list.iter().any(|h| at_an_end(&out, &h.item.check, &closings(&list))) {
        return Forced { text: None, left: Vec::new(), shortened };
    }
    let is_bad = |t: &str| bad_words(t, &list, &asked).iter().any(|v| v.kind == Kind::Words);
    if is_bad(&out) {
        shortened = true;
        // Half a JSON value is none.
        out = if wants_json(&list) { String::new() } else { blocks::without_bad(&out, &is_bad) };
        // A line may be one only in this answer: the rest of it stays.
        if is_bad(&out) {
            out = blocks::without_bad_lines(&out, &is_bad).unwrap_or(out);
        }
        if is_bad(&out) || is_bad(&finished(&out, &list)) || out.chars().filter(|c| c.is_alphanumeric()).count() < LEFT {
            return Forced { text: None, left: Vec::new(), shortened };
        }
    }
    // What is left may speak of something else.
    let list = held(rules, &asked, Some(&out), Spot::Answer);
    let fit = fitted(&out, &list, Goes::Anything, asked.outside);
    shortened |= fit.trim_end() != out.trim_end();
    let mut text = finished(&fit, &list);
    for (want, _) in needed(&list).filter(|(_, at)| *at == At::Any && !wants_json(&list)) {
        if !mentions(&text, want) {
            text = format!("{}\n\n{want}", text.trim_end());
        }
    }
    let left: Vec<Violation> = problems(&with_needed(&fit, &list), &list, &asked).into_iter().filter(|v| v.kind != Kind::Missing || !mentions(&text, &v.quote)).collect();
    // Nobody can take back what a customer has read, and no notice goes with
    // it: no answer in the wrong language, and none a program cannot read. A
    // picture by itself is not what "no emoji" leaves anywhere.
    let clear = |l: Lang| language::Judge::new(&asked, l).wrong(&without_needed(&fit, &list)).is_some_and(|w| w.clear);
    let never = |l: Lang| language::Judge::never(&asked, l).wrong(&without_needed(&fit, &list)).is_some_and(|w| w.clear);
    let wrong_language = has(&list, |c| matches!(c, Check::Answer(l) if clear(*l)) || matches!(c, Check::NotIn(l) if never(*l)));
    let no_use = asked.outside && (wrong_language || wants_json(&list) && as_json(&text).is_none());
    let picture = has(&list, |c| matches!(c, Check::NoEmoji)) && !text.contains(char::is_alphanumeric);
    if no_use || picture {
        return Forced { text: None, left: Vec::new(), shortened };
    }
    Forced { text: Some(text), left, shortened }
}
