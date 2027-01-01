//! Plain sentences of a rule file as checks: "Không bao giờ chạy git push."
//! is enforced like the line `Cấm lệnh: git push`, without a model and
//! without a token.
//!
//! Only a sentence that is understood to its last word becomes a check: a
//! word nobody here knows ("không push khi test chưa qua") leaves it to the
//! model, for a check that guesses would stop work the owner wants. Advice
//! ("nên", "prefer"), conditions, examples, quotations, tables and code are
//! never read as checks, and `(chỉ nhắc)` behind a sentence keeps it a
//! reminder. Settings → Rules and `/rules` show how every line was read, so
//! the owner sees what is enforced and what is only told.
//!
//! What stands around a sentence counts too. A heading about commits, an API
//! or the setup means that "at most 72 characters" speaks of those and not of
//! PUNI's answers ([`Subject`]); behind "không …," the words that say what to
//! do instead are never forbidden with it ([`other_way`]); and an exception
//! ("file tạm thì được") takes what it speaks of out of code's hands
//! ([`except`]).
//!
//! The grammar is a list of [`FORMS`] over words. A sentence written with
//! accents is compared with accents ("dùng" is not "đừng"); one written
//! without any is compared without.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use super::checks::{At, Check, GitStep, Item, Lang, Place, Unit, BANS};
use super::names;
use super::text::{bare, blocks, is_emoji, one_spelling, Block};

/// How a sentence is dealt with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// Code enforces it.
    Enforced,
    /// Code enforces a part of it; the model is told the rest.
    Partly,
    /// The model is told.
    Told(Why),
}

/// Why a sentence is only told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// It speaks about something only a reader can judge.
    Meaning,
    /// It is advice.
    Soft,
    /// It depends on something code cannot see.
    Condition,
    /// It is an example.
    Example,
    /// It speaks about the thing its heading names, not about the answers.
    Heading,
    /// Its heading tells what is forbidden, in words nobody here understands.
    Banned,
    /// It tells of a mistake, not what to do.
    Mistake,
    /// The owner wants it told.
    Asked,
}

/// One sentence of a rule and what it became.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    pub reading: Reading,
    pub items: Vec<Item>,
    /// How to write it so that code enforces it; "" when there is no way.
    pub hint: String,
    /// The heading, or the line above a list, for which it is only told; ""
    /// when its own words are the reason.
    pub under: String,
    /// The words above it that belong in front of it: "Không bao giờ", "Khi
    /// khách hỏi giá". Without them "chạy git push" says the opposite.
    pub opening: String,
}

impl Line {
    fn told(text: &str, why: Why, hint: String) -> Self {
        Self { text: text.trim().to_string(), reading: Reading::Told(why), items: Vec::new(), hint, under: String::new(), opening: String::new() }
    }
}

/// The sentences of a rule. The title counts where it says what they are
/// about ("Không được làm", "Khi nói về thuế", "Ví dụ").
pub fn lines(title: &str, text: &str) -> Arc<Vec<Line>> {
    static CACHE: LazyLock<Mutex<HashMap<(String, String, bool), Arc<Vec<Line>>>>> = LazyLock::new(Default::default);
    // (The hints are in the app's language.)
    let key = (title.to_string(), text.to_string(), crate::island::ui_vi());
    let cache = || CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(l) = cache().get(&key) {
        return l.clone();
    }
    // (Without the lock: no chat waits for the long text the page reads.)
    let l = Arc::new(read(title, text));
    let mut all = cache();
    // An editor asks again with every letter typed.
    if all.len() > 400 {
        all.clear();
    }
    all.insert(key, l.clone());
    l
}

/// What a heading above the headings of the rules is, going by its words and the
/// lines right `below` it: whether it begins a rule itself, and whether it is a ban
/// on what the rules under it name ("# Những điều cấm" above "## Git"). The name of
/// a document ("Quy tắc khi dùng PUNI", "Website bán hàng") is neither: it says
/// nothing of the lines below it.
pub(super) fn title_says(title: &str, below: &str) -> (bool, bool) {
    static LETTERS: LazyLock<Set> = LazyLock::new(|| Set::new("email|emails|e-mail|e-mails|mail|mails|thư|thư ngỏ|thư mời|công văn|tin nhắn|báo giá|letter|letters|cover letter|cover letters|message|messages|quotation|quotations|thank-you note|thank-you notes"));
    static RULES: LazyLock<Set> = LazyLock::new(|| Set::new("quy tắc|nguyên tắc|quy định|nội quy|rule|rules|guideline|guidelines"));
    // They only begin like "không" and "chỉ".
    static NAMES: LazyLock<Set> = LazyLock::new(|| Set::new("không gian|không khí|không dây|chỉ dẫn|chỉ thị|chỉ đạo|chỉ tiêu|chỉ số|chỉ huy|chỉ định"));
    let toks = tokens(unnumbered(title));
    let cx = Cx::new(&toks);
    let over = lead(title, &Around::default(), false);
    let around = over.around();
    let any = !below.trim().is_empty();
    let begins = match &over {
        _ if NAMES.at(&cx, 0).is_some() => false,
        // "# Không push" is a rule as it stands.
        Lead::Before(_, _, true) => return (true, false),
        _ if over.bans() || around.told == Some(Why::Banned) => {
            // Behind one line of introduction the ban still waits for its entries.
            let own: Vec<String> = unwrapped_lines(below).into_iter().filter(|l| !l.trim().is_empty()).collect();
            let waits = match &own[..] {
                [] => !any,
                // (No entry, and no "Cấm công cụ: …".)
                [l] => item(l).is_none() && !l.trim().trim_end_matches(':').contains(':') && lines(title, below).iter().all(|l| l.items.is_empty()),
                _ => false,
            };
            return (any, waits);
        }
        // (The lines below "Luôn:" can do without it.)
        Lead::Before(b, ..) => POS.at(&Cx::new(b), 0) != Some(b.len()),
        Lead::About(_) if !around.when.is_empty() || around.told == Some(Why::Example) => true,
        // ("Quy tắc trả lời email" names the document.)
        Lead::About(_) if RULES.within(&cx, 0) => false,
        Lead::About(_) => match around.told {
            Some(why) => why == Why::Mistake,
            None => around.answers || around.subject == Some(Subject::Elsewhere) && LETTERS.within(&cx, 0),
        },
    };
    (begins && any, false)
}

/// What a heading says its lines are about ("Khi nói về thuế"), and whether
/// the question alone tells ("Khi khách hỏi giá").
pub(super) fn topic(title: &str) -> (Vec<String>, bool) {
    let over = of_title(title);
    (over.around().when.clone(), over.around().asked)
}

// ------------------------------------------------------------------ words

#[derive(Debug, Clone, PartialEq)]
struct Word {
    /// In one spelling, lower case.
    low: String,
    /// Without accents.
    bare: String,
    raw: String,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(Word),
    /// In quotation marks, or in backticks (`true`).
    Lit(String, bool),
    Sep(char),
}

impl Tok {
    fn word(&self) -> Option<&Word> {
        match self {
            Tok::Word(w) => Some(w),
            _ => None,
        }
    }
}

fn bare_text(low: &str) -> String {
    low.chars().map(bare).collect()
}

fn word(raw: &str) -> Word {
    let low = one_spelling(raw);
    Word { bare: bare_text(&low), low, raw: raw.to_string() }
}

/// Words that end in a mark which belongs to them.
fn keeps_mark(low: &str) -> bool {
    matches!(low, "panic!" | "println!" | "dbg!" | "todo!" | "unimplemented!" | "c#" | "f#" | "c++")
}

fn push_word(out: &mut Vec<Tok>, raw: &str) {
    match raw {
        "-" | "–" | "—" | "--" => return out.push(Tok::Sep(if raw == "—" { '—' } else { '-' })),
        "->" | "=>" | "→" | "⇒" => return out.push(Tok::Sep('>')),
        "/" | "&" | "|" | "+" => return out.push(Tok::Sep('/')),
        _ => {}
    }
    // The marks of bold letters next to a quotation: "**Dùng `npm ci`.**"
    if raw.contains("**") && raw.chars().all(|c| matches!(c, '*' | '_' | '.' | ',' | ';' | ':' | '!' | '?' | '…' | '(' | ')')) {
        let rest: String = raw.chars().filter(|c| !matches!(c, '*' | '_')).collect();
        if !rest.is_empty() {
            push_word(out, &rest);
        }
        return;
    }
    // What stands behind a quotation: `git push`.
    if !raw.is_empty() && raw.chars().all(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '…' | '(' | ')' | '[' | ']')) {
        out.extend(raw.chars().map(|c| {
            Tok::Sep(match c {
                '[' => '(',
                ']' => ')',
                c => c,
            })
        }));
        return;
    }
    let mut s = raw;
    while let Some(c) = s.chars().next().filter(|c| matches!(c, '(' | '[')) {
        out.push(Tok::Sep('('));
        s = &s[c.len_utf8()..];
    }
    let mut after: Vec<char> = Vec::new();
    // "Không dùng TODO!!!"
    if s.ends_with("!!") {
        s = s.trim_end_matches('!');
        after.push('!');
    }
    loop {
        let Some(c) = s.chars().last() else { break };
        let low = s.to_lowercase();
        if keeps_mark(&low) {
            break;
        }
        // **bold** and *italic*, but not `src/**`.
        if s.ends_with("**") && !s.ends_with("/**") && !s.ends_with("\\**") && s.len() > 2 {
            s = &s[..s.len() - 2];
            continue;
        }
        if s.starts_with("**") && !s.starts_with("**/") && s.len() > 2 {
            s = &s[2..];
            continue;
        }
        if s.len() > 2 && s.starts_with(['*', '_']) && s.ends_with(['*', '_']) && !s.contains(['/', '.', '\\']) && !s[1..s.len() - 1].contains(['*', '_']) {
            s = &s[1..s.len() - 1];
            continue;
        }
        let closes = matches!(c, ')' | ']') && !s.contains(['(', '[']);
        let dot = c == '.' && !s.chars().all(|c| c == '.');
        if matches!(c, ',' | ';' | ':' | '!' | '?' | '…' | '。' | '，' | '：') || closes || dot {
            // "C:\", "a:b" keep theirs; so does "..." alone.
            after.push(match c {
                '，' => ',',
                '：' => ':',
                '。' => '.',
                ']' => ')',
                c => c,
            });
            s = &s[..s.len() - c.len_utf8()];
            continue;
        }
        break;
    }
    match s {
        "" => {}
        "—" => out.push(Tok::Sep('—')),
        "-" | "–" => out.push(Tok::Sep('-')),
        s => out.push(Tok::Word(word(s))),
    }
    out.extend(after.into_iter().rev().map(Tok::Sep));
}

/// Where the quotation that begins at `i` ends, when one begins there.
fn quotation(chars: &[char], i: usize) -> Option<usize> {
    let c = chars[i];
    let closes = |j: usize| match c {
        '`' | '"' => chars[j] == c,
        '“' | '”' => matches!(chars[j], '”' | '"' | '“'),
        '„' => matches!(chars[j], '“' | '”'),
        '«' => chars[j] == '»',
        '\'' | '‘' => matches!(chars[j], '\'' | '’') && !chars.get(j + 1).is_some_and(|n| n.is_alphanumeric()),
        _ => false,
    };
    (i + 1..chars.len()).find(|j| closes(*j)).filter(|e| *e > i + 1)
}

/// "git add .": the dot behind these words is the folder, not the end of the
/// sentence.
fn dot_is_folder(before: &str) -> bool {
    let mut words = before.split_whitespace().rev().map(|w| w.trim_matches(['(', '"', '`', '\'']).to_lowercase()).skip_while(|w| w.starts_with('-'));
    let (sub, program) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
    before.ends_with(char::is_whitespace) && matches!((program.as_str(), sub.as_str()), ("git", "add" | "stage" | "restore" | "checkout") | ("docker", "build"))
}

/// "C:\Program Files (x86)\App": where a path that begins at `from` ends when what
/// seems to be its first word (up to `to`) is the beginning of a name with blanks that
/// every PC has.
fn well_known(chars: &[char], from: usize, to: usize) -> usize {
    const NAMES: &[&[&str]] = &[&["program", "files", "(x86)"], &["program", "files"], &["documents", "and", "settings"]];
    let word: String = chars[from..to].iter().collect::<String>().to_lowercase();
    // From a drive on: "Program files" is no path.
    let begins = |first: &str| word.strip_suffix(first).is_some_and(|front| front.contains(':') && front.ends_with(['/', '\\']));
    let end = NAMES.iter().filter(|n| begins(n[0])).find_map(|n| {
        n[1..].iter().try_fold(to, |at, part| -> Option<usize> {
            let next = (at..chars.len()).find(|k| !chars[*k].is_whitespace()).filter(|k| *k > at)?;
            let end = next + part.chars().count();
            (end <= chars.len() && chars[next..end].iter().collect::<String>().eq_ignore_ascii_case(part) && !chars.get(end).is_some_and(|c| c.is_alphanumeric())).then_some(end)
        })
    });
    let Some(end) = end else { return to };
    (end..chars.len()).find(|k| chars[*k].is_whitespace() || matches!(chars[*k], '`' | '"' | '“' | '”' | '«' | '„')).unwrap_or(chars.len())
}

fn tokens(line: &str) -> Vec<Tok> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() || is_emoji(c) || c == '\u{fe0f}' {
            i += 1;
            continue;
        }
        if let Some(end) = quotation(&chars, i) {
            out.push(Tok::Lit(chars[i + 1..end].iter().collect::<String>().trim().to_string(), c == '`'));
            i = end + 1;
            continue;
        }
        let from = i;
        i += 1;
        while i < chars.len() && !chars[i].is_whitespace() && !matches!(chars[i], '`' | '"' | '“' | '”' | '«' | '„') {
            i += 1;
        }
        i = well_known(&chars, from, i);
        let raw: String = chars[from..i].iter().collect();
        match raw.strip_prefix('.') {
            Some(rest) if rest.chars().all(|c| matches!(c, '.' | ',' | ';' | ')' | '!')) && dot_is_folder(&chars[..from].iter().collect::<String>()) => {
                out.push(Tok::Word(word(".")));
                push_word(&mut out, rest);
            }
            _ => match verbs_in(&raw) {
                // "sửa/xoá": two things that are done, not a path.
                Some(l) => {
                    for (i, w) in l.iter().enumerate() {
                        out.extend((i > 0).then_some(Tok::Sep(',')));
                        push_word(&mut out, w);
                    }
                }
                None => push_word(&mut out, &raw),
            },
        }
    }
    shorthand(&mut out);
    out
}

/// The verbs in "sửa/xoá", "edit/delete".
fn verbs_in(raw: &str) -> Option<Vec<&str>> {
    const VERBS: &[&str] = &[
        "sửa", "xoá", "đọc", "ghi", "tạo", "mở", "chạy", "đổi", "thêm", "di chuyển", "chuyển", "chỉnh", "edit", "delete", "remove", "read", "write", "create", "modify", "change", "rename", "move", "open", "run", "add", "commit", "push", "merge",
    ];
    let parts: Vec<&str> = raw.split('/').collect();
    let verb = |p: &str| {
        let p = one_spelling(p.trim_end_matches(['.', ',', ';', ':', '!']));
        VERBS.iter().any(|v| one_spelling(v) == p)
    };
    (parts.len() > 1 && parts.iter().all(|p| verb(p))).then_some(parts)
}

/// "ko", "k", "hok" are "không", "đc" is "được": people type them in rules as
/// they do in a chat.
fn shorthand(toks: &mut [Tok]) {
    const NOT: &[&str] = &["ko", "hok", "hông", "hem", "hổng", "khg", "kô", "donot"];
    half_accented(toks);
    // ("kh", mostly, is a customer.)
    const MAY: &[&str] = &["đc", "dc", "đươc"];
    // ("20k", "k8s" and "k" in the middle of a sentence are other things.)
    let first = |toks: &[Tok], i: usize| i == 0 || matches!(toks[i - 1], Tok::Sep(',' | ';' | '.' | ':' | '-' | '(')) || toks[i - 1].word().is_some_and(|w| matches!(w.low.as_str(), "đối" | "được" | "em" | "bạn" | "và" | "puni"));
    let found: Vec<(usize, &str)> = (0..toks.len())
        .filter_map(|i| {
            let w = toks[i].word()?;
            let not = NOT.contains(&w.low.as_str()) || w.low == "k" && first(toks, i) && matches!(toks.get(i + 1), Some(Tok::Word(_)));
            not.then_some((i, "không")).or_else(|| (MAY.contains(&w.low.as_str()) && i > 0 && w.raw != "DC").then_some((i, "được")))
        })
        .collect();
    if found.is_empty() {
        return;
    }
    // A sentence typed without accents stays one.
    let accents = toks.iter().enumerate().any(|(i, t)| t.word().is_some_and(|w| w.low != w.bare) && !found.iter().any(|(k, _)| *k == i));
    for (i, full) in found {
        if let Tok::Word(w) = &mut toks[i] {
            w.bare = bare_text(full);
            w.low = if accents { full.to_string() } else { w.bare.clone() };
        }
    }
}

/// "Không xoa file", "không push lên nhanh main": accents that were left out in
/// a sentence that has some. Only what is no word there as it stands ("cam kết"
/// is no "cấm", "trả lời nhanh" no "nhánh").
fn half_accented(toks: &mut [Tok]) {
    // The word, what may stand behind it (empty: anything), and what is meant.
    const MEANT: &[(&str, &str, &str)] = &[
        ("khong", "", "không"), ("xoa", "", "xoá"), ("sua", "", "sửa"), ("duoc", "", "được"), ("lenh", "", "lệnh"), ("tep", "", "tệp"), ("tieng", "", "tiếng"), ("luon", "", "luôn"), ("dung", "", "dùng"), ("chay", "", "chạy"),
        ("thu", "mục|muc", "thư"), ("muc", "", "mục"), ("doc", "file|tệp|tep|thư|thu|nội", "đọc"), ("tao", "file|tệp|tep|thư|thu|thêm|mới", "tạo"), ("nhanh", "main|master|dev|develop|production|staging|chính", "nhánh"),
        ("chi", "sửa|sua|chạy|chay|dùng|dung|trả|tra|được|duoc|đọc|doc", "chỉ"), ("tra", "lời|loi", "trả"), ("loi", "bằng|bang|tối|ngắn|khách|tiếng|tieng", "lời"), ("bang", "tiếng|tieng", "bằng"), ("viet", "", "viết"), ("noi", "", "nói"),
        ("toi", "đa", "tối"), ("cau", "", "câu"), ("cai", "thư|thêm|gói|phần|đặt", "cài"),
    ];
    // ... and where it is a word as it stands: "nội dung", "dung lượng", "ăn
    // chay" (the word, what is in front of it, what is behind it).
    const AS_IT_IS: &[(&str, &str, &str)] = &[("dung", "nội|noi|chân|hình|bao|khoan", "lượng|luong|dịch|môi|hoà|túng|thứ|tích"), ("chay", "ăn|món|đồ|cơm|quán|tiệm", ""), ("cau", "trầu|cây|quả|buồng", "")];
    let has = |f: &dyn Fn(&Word) -> bool| toks.iter().filter_map(Tok::word).any(f);
    if !has(&|w| w.low != w.bare) || !has(&|w| w.low == w.bare && MEANT.iter().any(|(k, ..)| *k == w.low)) {
        return;
    }
    let low = |t: Option<&Tok>| t.and_then(Tok::word).map(|w| w.low.clone()).unwrap_or_default();
    let found: Vec<(usize, String)> = (0..toks.len())
        .filter_map(|i| {
            let (w, next, before) = (low(toks.get(i)), low(toks.get(i + 1)), low(i.checked_sub(1).and_then(|k| toks.get(k))));
            let among = |l: &str, t: &str| !t.is_empty() && l.split('|').any(|b| one_spelling(b) == t);
            if AS_IT_IS.iter().any(|(k, front, behind)| *k == w && (among(front, &before) || among(behind, &next))) {
                return None;
            }
            let (_, _, full) = MEANT.iter().find(|(k, behind, _)| *k == w && (behind.is_empty() || behind.split('|').any(|b| one_spelling(b) == next)))?;
            // "tiếng Viet"
            let full = if w == "viet" && i > 0 && matches!(low(toks.get(i - 1)).as_str(), "tiếng" | "tieng") { "việt" } else { full };
            Some((i, one_spelling(full)))
        })
        .collect();
    for (i, full) in found {
        if let Tok::Word(w) = &mut toks[i] {
            w.low = full;
        }
    }
}

/// A keyword: a word in both spellings.
struct Kw {
    low: String,
    bare: String,
}

/// The words at hand and how they are compared.
struct Cx<'a> {
    toks: &'a [Tok],
    /// The sentence is written with accents.
    marked: bool,
    /// Only that files are brought into a folder, or out of it, is looked for
    /// ([`read_whole`]).
    carries: bool,
    /// What [`acts_at`] found at a place: many forms ask for it there.
    acts: RefCell<HashMap<usize, Vec<(Cap, usize)>>>,
    /// Where [`FILLER`] ends at a place: every form that finds none of its own
    /// words there asks for it.
    fillers: RefCell<HashMap<usize, Option<usize>>>,
}

impl<'a> Cx<'a> {
    fn new(toks: &'a [Tok]) -> Self {
        Self::with(toks, marked(toks))
    }

    fn with(toks: &'a [Tok], marked: bool) -> Self {
        Self { toks, marked, carries: false, acts: RefCell::default(), fillers: RefCell::default() }
    }

    fn carrying(toks: &'a [Tok]) -> Self {
        Self { carries: true, ..Self::new(toks) }
    }

    /// Where the words at `at` that say nothing end.
    fn filler(&self, at: usize) -> Option<usize> {
        if let Some(known) = self.fillers.borrow().get(&at) {
            return *known;
        }
        let found = FILLER.at(self, at);
        self.fillers.borrow_mut().insert(at, found);
        found
    }

    fn same(&self, k: &Kw, at: usize) -> bool {
        let Some(w) = self.toks.get(at).and_then(Tok::word) else { return false };
        // Without accents "dung" may be "dùng" (use) or "đừng" (do not).
        w.low == k.low || !self.marked && w.bare == k.bare && k.low != "đừng"
    }

    /// Where the word sequence `seq` ends when it stands at `at`.
    fn seq(&self, seq: &[Kw], at: usize) -> Option<usize> {
        seq.iter().enumerate().all(|(i, k)| self.same(k, at + i)).then_some(at + seq.len())
    }

    fn sep(&self, at: usize) -> Option<char> {
        match self.toks.get(at) {
            Some(Tok::Sep(c)) => Some(*c),
            _ => None,
        }
    }
}

/// `a b|c|d e` as word sequences, the longest first.
fn alternatives(text: &str) -> Vec<Vec<Kw>> {
    let mut out: Vec<Vec<Kw>> = text
        .split('|')
        .map(|a| {
            a.split_whitespace()
                .map(|w| {
                    let low = one_spelling(w);
                    Kw { bare: bare_text(&low), low }
                })
                .collect::<Vec<_>>()
        })
        .filter(|a| !a.is_empty())
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.len()));
    out
}

struct Set(Vec<Vec<Kw>>);

impl Set {
    fn new(text: &str) -> Self {
        Self(alternatives(text))
    }

    /// The longest of its phrases that stands at `at`.
    fn at(&self, cx: &Cx, at: usize) -> Option<usize> {
        self.0.iter().find_map(|s| cx.seq(s, at))
    }

    /// Whether one of its phrases stands anywhere in `from..`.
    fn within(&self, cx: &Cx, from: usize) -> bool {
        (from..cx.toks.len()).any(|i| self.at(cx, i).is_some())
    }
}

macro_rules! set {
    ($name:ident, $text:expr) => {
        static $name: LazyLock<Set> = LazyLock::new(|| Set::new($text));
    };
}

set!(
    FILLER,
    "hãy|nhé|nha|ạ|thì|các|những|mọi|tất cả|bất kỳ|bất kì|bất cứ|cứ|vui lòng|làm ơn|please|pls|plz|the|a|an|any|all|ever|also|just|simply|đây|sau đây|following|nào|gì|hết|bạn|you|puni|của tôi|của mình|my|your|này|this|that|these|those|cho tôi|cho mình|đấy|nhá|nhe|nghe|nghen|hen|đâu|đó|kia|ấy|nữa|bao giờ|giúp|giùm|hộ|nha em|nhé em|nhá em|nhe em|nghe em|nha cưng|nhé cưng|nha bot|nhé bot|anymore|any more|again|v.v|vv|etc|luôn luôn|tuyệt đối|absolutely|strictly|explicitly|dù thế nào|dù bất kỳ lý do gì|trong mọi trường hợp|trong mọi tình huống|trong mọi hoàn cảnh|trong bất kỳ trường hợp nào|trong bất kì trường hợp nào|trong bất cứ trường hợp nào|dưới mọi hình thức|dưới bất kỳ hình thức nào|bằng mọi giá|vì bất kỳ lý do gì|vì bất kỳ lý do nào|vì bất cứ lý do gì|với bất kỳ lý do gì|với bất kỳ lý do nào|với bất cứ lý do gì|mọi lúc|mọi lúc mọi nơi|under any circumstances|under any circumstance|under any condition|under any conditions|in any circumstances|in any situation|in any case|in any way|on any account|by any means|at any time|at any point|at all times|for any reason|for whatever reason|whatsoever|at all|either|as well|hoàn toàn"
);
// Advice, not a rule.
set!(
    SOFT,
    "nên|không nên|tránh|hạn chế|cố gắng|cố|ưu tiên|có thể|thường|thường xuyên|nếu được|khi có thể|khi hợp lý|hầu hết|đa số|phần lớn|càng|prefer|prefers|preferably|avoid|try|should|shouldn't|where possible|when possible|if possible|whenever possible|as much as possible|ideally|usually|generally|typically|consider|may|might|mostly|sparingly|minimize|minimise|unnecessary|không cần thiết|thừa|quá nhiều|too many|too much"
);
// "should never" is a rule all the same.
set!(FIRM, "should never|should always|should not ever|you should always|you should never");
// What a sentence depends on.
set!(
    CONDITION,
    "nếu|khi|trừ|ngoại trừ|trừ phi|miễn là|miễn sao|chừng nào|cho đến khi|trong trường hợp|đối với|với|if|when|whenever|unless|except|while|until|as long as|once|during|provided|only if|sau khi|trước khi|before|after|otherwise|nếu không"
);
set!(
    REASON,
    "vì|bởi vì|bởi|because|since|to avoid|to prevent|to keep|to ensure|so that|so|in order to|as it|as this|as they|as we|để tránh|để không|để đảm bảo|để giữ|để khỏi|nhằm|kẻo|do đó|therefore|it breaks|it causes"
);
set!(NO_MATTER, "no exceptions|without exception|without exceptions|không có ngoại lệ|không ngoại lệ|không trừ trường hợp nào|no matter what|whatever happens|dù có chuyện gì|dù thế nào|bất kể lý do gì|trong mọi trường hợp|under any circumstances|at any time");
// Words that open an example wherever they stand first.
set!(EXAMPLE, "ví dụ|vd|chẳng hạn|chẳng hạn như|câu sai|câu đúng|câu mẫu|câu trả lời mẫu|example|examples|for example|e.g|eg|do and don't|before and after|sample|samples");
// Words that make a heading or a label one of examples only when it says
// nothing else: "Sai:", "Good", but not "Làm đúng quy trình", "Mẫu hoá đơn".
set!(EXAMPLE_ALONE, "sai|đúng|mẫu|mẫu câu|bad|good|wrong|right|correct|incorrect|trước đây|cũ|old");
// The words of advice that stand for the verb of a line which opens a list.
set!(MODAL, "nên|không nên|tránh|hạn chế|cố gắng|should|shouldn't|avoid|try to|prefer|consider|ideally|nếu được|khi có thể|if possible|when possible|where possible");
// Labels that change nothing about what follows.
set!(NOTE, "lưu ý|chú ý|note|important|quan trọng|warning|cảnh báo|bắt buộc|nhớ|nhớ rằng|remember|quy tắc|rule|rules|yêu cầu|nguyên tắc|must");
set!(TOLD, "chỉ nhắc|remind only|nhắc thôi|chỉ nhắc model|chỉ nhắc ai");

// ----------------------------------------------------------------- grammar

/// Named groups of the forms: `{neg}` and so on.
const GROUPS: &[(&str, &str)] = &[
    (
        "neg",
        "tuyệt đối không cho phép|tuyệt đối không cho|tuyệt đối không bao giờ được|tuyệt đối không được phép|tuyệt đối không được|tuyệt đối không bao giờ|tuyệt đối không|không bao giờ được phép|không bao giờ được|không bao giờ|không được phép|không được|đừng bao giờ|đừng có|đừng|cấm tuyệt đối|tuyệt đối cấm|nghiêm cấm|cấm không được|cấm|không cho phép|không cho|không bao giờ cho phép|không đồng ý cho|không|chớ có|chớ|không hề|never ever|never|do not ever|do not|don't ever|don't|dont|does not|doesn't|must never|must not ever|must not|mustn't|should never|shall not|shall never|may not|can not|cannot|can't|not allowed to|you are not allowed to|it is forbidden to|forbidden to|forbidden|under no circumstances|may never|can never|nobody may|no one may|nobody can|no one can|nobody is allowed to|no one is allowed to|you are not permitted to|not permitted to|it is not allowed to|it's not allowed to|don't you dare|không ai được phép|không ai được|không có quyền|xin đừng|làm ơn đừng|not",
    ),
    ("no", "no|no more|zero"),
    ("gitstep", "commit or push|push or commit|committing or pushing|commit hay push|commit hoặc push|commit và push|push hay commit|push hoặc commit|push và commit|commit|push|committing|pushing"),
    // "Không có Docker" says what there is, "không có TODO" what is wanted.
    ("none", "không có|không để lại|không còn"),
    ("subj", "dự án này|dự án|project này|repo này|chúng tôi|chúng ta|ta|bạn|em|cháu|con bot|bot|trợ lý ai|trợ lý ảo|ai|agent|trợ lý|model|we|you|i|this project|the project|this repo|this repository|the agent|the assistant|the model|the ai|agents|the agents|ai agents"),
    ("pos", "luôn luôn phải|luôn phải|phải luôn luôn|phải luôn|luôn luôn|luôn|phải|bắt buộc phải|bắt buộc|cần phải|cần|hãy luôn|hãy|always|you must always|you must|must always|must|you should always|should always|make sure to|make sure you|be sure to|đều phải|đều|please always"),
    ("only", "chỉ được phép|chỉ được|chỉ|only ever|only|you may only|you can only|may only|can only"),
    ("me", "tôi|mình|anh|chị|em|sếp|chủ|chủ máy|người dùng|user|me|the user|i|us|the owner|owner|the human|human|bạn"),
    (
        "asked",
        "yêu cầu|cho phép|bảo|nói|đồng ý|xác nhận|duyệt|nhờ|kêu|ra lệnh|chỉ định|ask|asks|asked|request|requests|requested|say|says|said|tell|tells|told|approve|approves|approved|confirm|confirms|confirmed|allow|allows|allowed|instruct|instructs|instructed|agree|agrees|agreed|want it|wants it|permission|approval",
    ),
    ("askedtail", "by the user|by me|by the owner|bởi tôi|bởi người dùng|from me|from the user|rõ ràng|rõ|trực tiếp|cụ thể|explicitly|specifically|so|you|to|it|for it|first|trước|to do so|otherwise|bằng văn bản|điều đó|việc đó|làm vậy|như vậy"),
    (
        "perm",
        "asking|permission|approval|confirmation|consent|being asked|being told|checking|confirming|my|explicit|explicitly|prior|the user's|user's|user|with|me|the user|first|from|the owner|owner|asked|instruction|instructions|request|a|an|the|beforehand|express",
    ),
    (
        "askv",
        "hỏi ý kiến|hỏi lại|hỏi xin phép|hỏi trước|hỏi|xin phép|xin ý kiến|xin xác nhận|xác nhận lại với|xác nhận lại|xác nhận với|xác nhận|ask for permission|ask for approval|ask for confirmation|ask for my approval|ask for my permission|ask permission|ask for|ask|get approval|get my approval|get approval from|get permission|get my permission|get permission from|get confirmation|get my confirmation|confirm with|confirm|check with|request approval|request permission|seek approval|seek permission",
    ),
    ("exec", "chạy lệnh|chạy|dùng lệnh|sử dụng lệnh|gọi lệnh|thực thi lệnh|thực thi|thực hiện lệnh|gõ lệnh|gõ|run|execute|running|executing|run the command|run command|runs"),
    ("use", "chạy|dùng|sử dụng|gọi|xài|run|use|call|invoke|launch|running|using|calling|invoking|launching|lệnh|dùng tới|dùng đến|uses"),
    // To install a program is not to use it.
    ("install", "cài đặt thêm|cài đặt|cài thêm|cài lại|cài mới|cài|install|installing|reinstall|set up|setup|setting up"),
    ("aprogram", "phần mềm|ứng dụng|chương trình|công cụ|gói thư viện|thư viện|gói|app|program|software|tool|package|library"),
    ("onthepc", "desktop|vào máy|lên máy|về máy|trên máy|vào dự án|toàn cục|on this pc|on my pc|on this computer|on my computer|globally"),
    ("cmdnoun", "lệnh|câu lệnh|command|commands|như|like|such as|kiểu|shell command|shell commands|terminal|shell"),
    ("them", "it|them|nó|chúng|chúng nó|file này|tệp này|thư mục này|các file này|các tệp này"),
    ("flagnoun", "flag|flags|option|options|switch|cờ|tham số|tuỳ chọn"),
    ("anyq", "gì|nào|nào cả|gì cả|bất kỳ|bất cứ thứ gì|bất kỳ thứ gì|bất cứ cái gì|thứ gì|thứ gì cả|cái gì|cái gì cả|anything|anything at all|any|nào khác"),
    ("edit", "sửa đổi|sửa chữa|chỉnh sửa|sửa|đụng vào|đụng đến|đụng tới|đụng|chạm vào|chạm đến|động vào|động đến|động tới|thay đổi|cập nhật|ghi đè lên|ghi đè|ghi vào|đổi tên|di chuyển|can thiệp vào|modify|edit|touch|change|alter|update|overwrite|write to|rename|move|modifying|editing|touching|changing|altering|updating|overwriting|writing to|renaming|moving|make changes to|make any changes to|make a change to|make edits to|make any edits to|making changes to|making any changes to"),
    ("del", "xoá bỏ|xoá đi|xoá|delete|remove|deleting|removing|gỡ|gỡ bỏ"),
    ("create", "tạo ra|tạo thêm|tạo mới|tạo|sinh ra|viết thêm|thêm|create|add|make|generate|creating|adding|making|generating|write|writing"),
    ("read", "đọc|mở|xem|truy cập vào|truy cập|in nội dung|in ra|hiển thị|read|open|access|view|print|reading|opening|accessing|viewing|printing|cat"),
    ("files", "file|files|tệp|tệp tin|tập tin|thư mục|folder|folders|directory|directories|document|documents|tài liệu"),
    ("filewords", "file|files|tệp|tệp tin|tập tin"),
    ("folderwords", "thư mục|folder|folders|directory|directories"),
    // To bring files somewhere, or away from there, is not to rename what lies there.
    ("bring", "chuyển|di chuyển|dời|đưa|bỏ|để|mang|copy|sao chép|chép|move|moving|copying|put|putting|drop|bring"),
    ("take", "chuyển|di chuyển|dời|đưa|mang|lấy|move|moving|take|taking"),
    ("elsewhere", "ra ngoài|ra chỗ khác|ra nơi khác|ra thư mục khác|sang chỗ khác|sang nơi khác|sang thư mục khác|đi chỗ khác|đi nơi khác|elsewhere|somewhere else|anywhere else|out"),
    // What stands in a file: "Không xoá dữ liệu trong file KhachHang.csv."
    ("rows", "dữ liệu|dữ liệu khách hàng|dữ liệu khách|dữ liệu gốc|dữ liệu cũ|số liệu|bản ghi|dòng dữ liệu|dòng|hàng|thông tin|data|customer data|rows|row|records|record|lines|line|entries"),
    ("inside", "nội dung|content|contents|text|gì|cái gì|thứ gì|mọi thứ|bất cứ thứ gì|bất kỳ thứ gì|anything|everything"),
    ("infile", "trong|ở trong|bên trong|nằm trong|của|ở|khỏi|ra khỏi|file|tệp|in|inside|within|of|from|out of"),
    ("hand", "directly|trực tiếp|by hand|manually|bằng tay|thủ công|một cách thủ công"),
    ("new", "mới|new|thêm|khác|additional|extra|more"),
    ("add", "thêm|cài đặt|cài thêm|cài|dùng thêm|dùng|sử dụng|kéo thêm|kéo|add|install|introduce|use|pull in|bring in|adding|installing|introducing|using|import|đưa thêm"),
    ("dep", "thư viện|package|packages|gói thư viện|gói|dependency|dependencies|library|libraries|phụ thuộc|npm package|npm packages|third-party package|third-party packages|third-party library|third-party libraries|external dependency|external dependencies|external library|external libraries|thư viện ngoài|thư viện bên ngoài|thư viện bên thứ ba|package bên ngoài|framework|frameworks"),
    ("depnew", "mới|ngoài|bên ngoài|khác|thêm|new|external|third-party|third party|additional|extra|của bên thứ ba|bên thứ ba|vào dự án|vào project|to the project|to this project"),
    ("renew", "update|updating|upgrade|upgrading|bump|bumping|cập nhật|nâng cấp|nâng phiên bản|nâng version"),
    ("version", "phiên bản|phiên bản của|version|versions|version of|versions of"),
    ("write", "dùng|sử dụng|viết|để lại|để|thêm|chèn|giữ lại|giữ|có|xài|đưa|use|write|leave|leave behind|add|introduce|insert|include|put|using|writing|leaving|adding|have|contain|output|emit"),
    ("inuse", "type|types|comment|comments|statement|statements|to the code|to code|to my code|to your code|to the codebase|into the code|into code|trong code|in code|in the code|trong mã nguồn|trong mã|in the codebase|in production code|in source code|in your code|in my code|vào code|trong source|in source files|in files"),
    ("emoji", "emoji|emojis|emoticon|emoticons|icon cảm xúc|biểu tượng cảm xúc|hình cảm xúc|mặt cười|icon"),
    ("markdown", "markdown|định dạng markdown|cú pháp markdown|ký hiệu markdown|markdown formatting|markdown syntax"),
    ("useword", "dùng từ|dùng|sử dụng từ|sử dụng|use the word|use|using|xài từ"),
    ("say", "nói ra|nói|viết|ghi|nhắc đến|nhắc tới|nhắc|đề cập đến|đề cập|hứa hẹn|hứa|say|write|mention|promise|output|include|saying|writing|mentioning|promising|utter|trả lời|answer|reply|cam kết"),
    ("wordnoun", "cụm từ|từ ngữ|từ|câu|chữ|những câu như|các từ như|những từ như|các cụm từ|the word|the words|the phrase|the phrases|word|words|phrase|phrases|like|such as|như|rằng|that|là"),
    ("tool", "công cụ|tool|tools"),
    ("web", "tìm trên mạng|tìm kiếm trên mạng|tìm web|tìm kiếm web|tra mạng|tra cứu trên mạng|truy cập web|duyệt web|web search|search the web|search the internet|search online|browse the web|browse the internet|access the web|use the web|searching the web|browsing the web"),
    (
        "online",
        "lên mạng|vào mạng|truy cập internet|truy cập mạng|truy cập vào internet|vào internet|lên internet|dùng internet|sử dụng internet|kết nối internet|kết nối mạng|kết nối ra ngoài|access the internet|accessing the internet|go online|going online|use the internet|using the internet|connect to the internet|connecting to the internet|make network requests|make network calls|making network requests|access the network|use the network",
    ),
    // Who wants no files from the web still has things looked up there.
    (
        "fetchfile",
        "tải file từ mạng|tải file từ internet|tải tệp từ mạng|tải tệp từ internet|tải file từ trên mạng|tải file trên mạng|tải file từ mạng về|tải file từ mạng về máy|tải file từ internet về|tải file từ internet về máy|download files from the internet|download files from the web|downloading files from the internet|downloading files from the web",
    ),
    ("fetchall", "tải từ trên mạng|tải từ mạng|tải từ internet|tải gì từ mạng|tải gì từ internet|download anything from the internet|download from the internet|downloading from the internet"),
    ("data", "dữ liệu|dữ liệu của tôi|dữ liệu khách hàng|dữ liệu của khách|dữ liệu người dùng|dữ liệu thật|dữ liệu gốc|data|my data|the data|user data|customer data|production data|real data"),
    ("database", "database|databases|the database|cơ sở dữ liệu|csdl|db|bảng dữ liệu|bảng trong database|bảng trong cơ sở dữ liệu|dữ liệu trong database|dữ liệu trong cơ sở dữ liệu|database table|database tables|bản ghi|bản ghi trong database|records|database records|rows"),
    ("helper", "subagent|subagents|sub-agent|sub-agents|agent con|agent phụ|trợ lý phụ|helper agent|helper agents|sub agents"),
    ("spawnv", "tạo|gọi|dùng|sử dụng|spawn|use|start|launch|spawning|using|starting|launching|giao việc cho|delegate to"),
    ("secret", "khoá api|api key|api keys|key api|khoá bí mật|khoá|mật khẩu|password|passwords|secret|secrets|token|tokens|access token|access tokens|credential|credentials|thông tin đăng nhập|thông tin bí mật|thông tin nhạy cảm|bí mật|private key|private keys|secret key|secret keys|api token|api tokens"),
    // ... and what is one beside another: "secrets or keys".
    ("othersecret", "khoá api|api key|api keys|key api|khoá bí mật|khoá|mật khẩu|password|passwords|secret|secrets|token|tokens|access token|access tokens|credential|credentials|thông tin đăng nhập|thông tin bí mật|bí mật|private key|private keys|secret key|secret keys|api token|api tokens|keys|key|certificate|certificates|chứng chỉ|mã pin|mã otp|cookie|cookies"),
    ("secretv", "ghi|để|lưu|viết|hardcode|hard-code|hard code|commit|in|log|đưa|nhúng|gửi|chèn|write|store|put|include|expose|print|logging|committing|hardcoding|hard-coding|storing|writing|exposing|send|leak|để lộ|làm lộ|lộ|tiết lộ|chia sẻ|reveal|disclose|share|revealing|sharing"),
    ("secretin", "vào câu trả lời|trong câu trả lời|vào tin nhắn|trong tin nhắn|cho khách|cho khách hàng|với khách|cho ai|với ai|cho bất kỳ ai|in answers|in an answer|in your answers|in replies|in a reply|in messages|in the chat|in chat|to customers|to anyone|with anyone|vào code|vào mã nguồn|trong code|trong mã nguồn|vào file|trong file|vào repo|vào git|lên git|in code|in the code|in source code|in the source code|into the code|to the repo|to git|to the repository|in the repo|in the repository|in files|in logs|ra log|vào log|trong log|vào source|ra ngoài|thẳng vào code|trực tiếp vào code|trực tiếp trong code|cứng trong code|cứng vào code"),
    ("changes", "changes|change|code changes|edits|modifications|updates|code|anything|thay đổi|sửa đổi|chỉnh sửa|mã nguồn|mã|gì"),
    ("hookv", "bỏ qua|skip|bypass|tắt|skipping|bypassing|disable|disabling|vượt qua"),
    ("hooks", "git hook|git hooks|hook|hooks|pre-commit|pre-commit hook|pre-commit hooks|commit hook|commit hooks"),
    ("deploy", "deploy|triển khai|deploying|phát hành|release|releasing|publish|publishing|đưa lên production|lên production"),
    ("deployto", "lên production|lên prod|to production|to prod|lên server|lên máy chủ|to the server|bản mới|new versions|a new version|anything|lên môi trường thật|the app|the site|website"),
    ("sendv", "gửi|send|sending|nhắn|soạn và gửi"),
    ("mail", "email|emails|mail|tin nhắn|tin|message|messages|thư|gì|bất cứ thứ gì|bất kỳ thứ gì|anything"),
    ("sendto", "tôi|mình|khách|khách hàng|người dùng|với tôi|với mình|với khách|với khách hàng|với người dùng|cho tôi|cho khách|cho khách hàng|cho ai|cho ai cả|cho bất kỳ ai|cho bất cứ ai|cho người khác|cho người ngoài|cho người lạ|cho bên thứ ba|cho đối tác|cho nhân viên|ra ngoài|ra bên ngoài|đi đâu|đi đâu cả|to me|to the user|to users|to customers|to anyone|to anybody|to other people|to third parties|outside|me|the user|users|customers|to|user|mọi người"),
    ("sorry", "nói xin lỗi|nói lời xin lỗi|gửi lời xin lỗi|xin lỗi khách|xin lỗi khách hàng|xin lỗi người dùng|xin lỗi tôi|say you are sorry|say you're sorry|apologize to me|apologize to the user|apologize to customers|lời xin lỗi|xin lỗi|apologize|apologizing|apologise|apologising|apologies|an apology|apology|say sorry|saying sorry"),
    ("dash", "em dash|em dashes|em-dash|em-dashes|dấu gạch ngang dài|gạch ngang dài"),
    ("here", "dự án|dự án này|project|project này|repo|repo này|thư mục dự án|thư mục dự án này|thư mục này|thư mục làm việc|thư mục hiện tại|thư mục project|the project|this project|the repo|this repo|the repository|this repository|the project directory|the project folder|the project root|the project root folder|the project root directory|the root of the project|thư mục gốc của dự án|thư mục gốc dự án|thư mục gốc|the working directory|the current directory|the workspace|this workspace|this directory|this folder|workspace|the repo folder|the repository folder|the repo directory|the repository root|the repo root|the workspace folder|the workspace directory|the project dir|the current folder|the current project|current project|the current working directory|the current repo|the current repository|the working folder|project folder|project directory|repo folder|folder project|folder dự án|folder này|thư mục repo|thư mục workspace|thư mục gốc của dự án|the codebase|this codebase"),
    ("beyond", "ngoài|bên ngoài|ở ngoài|nằm ngoài|ra ngoài|ra bên ngoài|vào bên ngoài|outside|outside of|anything outside|anything outside of"),
    ("software", "phần mềm|ứng dụng|chương trình|software|programs|applications|apps|phần mềm lạ|chương trình lạ"),
    ("gitobj", "code|mã|mã nguồn|lên|git|github|gitlab|remote|to|the|repo|repository|repo từ xa|changes|change|thay đổi|vào git|anything|commits|commit|nhánh|branch|branches|lên git|lên github|lên remote|gì|vào|into|on|your"),
    ("pr", "pull request|pull requests|pr|prs|merge request|merge requests|mr|mrs"),
    ("straight", "thẳng lên|thẳng vào|trực tiếp lên|trực tiếp vào|thẳng|trực tiếp|directly to|directly into|directly on|directly|straight to|straight into|lên|vào|to|into|on|onto|trên|ở"),
    ("branchnoun", "nhánh|branch|the branch|branches|the"),
    ("answer", "câu trả lời nào cũng|tin nhắn nào cũng|mỗi lần trả lời|mọi tin nhắn|all answers|all replies|all responses|all messages|every message|each message|câu trả lời|mỗi câu trả lời|mọi câu trả lời|phản hồi|mỗi phản hồi|mỗi tin nhắn|tin nhắn|trả lời|lời đáp|answer|answers|reply|replies|response|responses|each answer|each reply|each response|every answer|every reply|every response|your answers|your replies|your responses|the answer|the response|the reply|respond"),
    ("be", "là|thì|phải|luôn|luôn luôn|cần|bắt buộc|phải là|nên là|must be|must|should always be|is|are|be|must always be|must always|dài|chỉ|only|gồm|gói gọn"),
    ("speak", "trả lời|phản hồi|giao tiếp|nói chuyện|nói|trao đổi|viết câu trả lời|xưng hô|đối thoại|chat|respond|reply|answer|speak|communicate|talk|responding|replying|answering|write your answers|write answers|write replies|write responses|hồi đáp"),
    ("talkto", "tôi|mình|khách|khách hàng|kh|với kh|cho kh|người dùng|với tôi|với mình|với khách|với khách hàng|với người dùng|cho tôi|cho khách|to me|to the user|to users|to customers|me|the user|users|customers|to|user|mọi người"),
    ("inlang", "bằng|in|with|bằng ngôn ngữ|theo|sang|using"),
    ("langtail", "có dấu|đầy đủ dấu|có dấu đầy đủ|only|always|at all times|luôn|thôi|và không dùng ngôn ngữ khác|chuẩn|tự nhiên|trừ code|trừ mã nguồn|trừ tên biến|trừ thuật ngữ|trừ thuật ngữ kỹ thuật|trừ từ chuyên ngành|except code|except for code|except technical terms|except for technical terms|kể cả khi tôi hỏi bằng tiếng anh|kể cả khi được hỏi bằng tiếng anh|kể cả khi khách hỏi bằng tiếng anh|even if asked in english|even when asked in english|regardless of the language used|dù khách hỏi bằng tiếng gì|dù được hỏi bằng tiếng gì"),
    ("atmost", "tối đa là|tối đa|không quá|không vượt quá|không được quá|không được vượt quá|không dài quá|không được dài quá|dưới|ít hơn|nhiều nhất|nhiều nhất là|at most|no more than|no longer than|not exceed|must not exceed|under|below|fewer than|less than|max|maximum|maximum of|a maximum of|up to|within|limited to|trong vòng|gói gọn trong|gọn trong|never exceed|don't exceed|do not exceed|may not exceed|cannot exceed|can't exceed|can not exceed|should never exceed|must never exceed|shall not exceed|no higher than|no larger than|not more than|không cao hơn|không nhiều hơn|không được hơn|không được cao hơn"),
    ("keep", "giữ|giữ cho|keep|limit|giới hạn|hạn mức|restrict|viết"),
    ("ending", "kết thúc|kết|chốt|end|ends|ending|finish|close|sign off|ký tên|kết lại"),
    ("starting", "bắt đầu|mở đầu|mở lời|start|starts|begin|begins|open|opens|starting|beginning"),
    ("withw", "bằng câu|bằng dòng|bằng từ|bằng chữ|bằng|với câu|với dòng|với|with the line|with the phrase|with the words|with the word|with|là|by saying|by"),
    ("atend", "cuối câu trả lời|cuối mỗi câu trả lời|ở cuối mỗi câu trả lời|ở cuối câu trả lời|cuối mỗi tin nhắn|cuối tin nhắn|cuối mỗi phản hồi|vào cuối câu trả lời|vào cuối mỗi câu trả lời|at the end of every answer|at the end of each answer|at the end of every reply|at the end of each reply|at the end of every response|at the end of each response|at the end of answers|ở cuối|cuối cùng"),
    ("atstart", "đầu câu trả lời|đầu mỗi câu trả lời|ở đầu mỗi câu trả lời|ở đầu câu trả lời|vào đầu mỗi câu trả lời|đầu mỗi tin nhắn|at the start of every answer|at the start of each answer|at the beginning of every answer|at the beginning of each answer|at the start of every reply|at the start of each reply|at the beginning of every reply|at the beginning of each reply|at the start of every response|at the beginning of every response|at the beginning of each response|ở đầu"),
    ("putv", "ghi thêm|ghi rõ|ghi|thêm câu|thêm dòng|thêm|kèm theo|kèm câu|kèm|nêu rõ|nêu|có câu|có dòng|có|chứa|include|add|write|mention|contain|contains|includes|say|state|append|viết|đính kèm|để"),
    ("inanswer", "trong câu trả lời|trong mỗi câu trả lời|trong mọi câu trả lời|vào câu trả lời|vào mỗi câu trả lời|in every answer|in each answer|in every reply|in each reply|in every response|in each response|in your answers|in your replies|in your responses|in answers|in replies|in responses|in all responses|in all answers|when answering|when replying|khi trả lời|khi trả lời khách|khi trả lời tôi"),
    ("json", "json|json hợp lệ|valid json|raw json|pure json|json thuần|đúng json|json object|json only|a json object|a valid json object|định dạng json"),
    ("give", "trả lời|trả về|xuất ra|xuất|in ra|phản hồi|output|respond|reply|return|answer|respond with|reply with|answer with|respond in|reply in|answer in|return only|output only|đưa ra"),
    ("as", "bằng|dạng|dưới dạng|theo dạng|theo định dạng|ở dạng|in|with|as|là"),
    ("notuse", "thay vì|thay cho|instead of|rather than|not|không dùng|không phải|never use|never|chứ không dùng|chứ không phải|chứ không|chứ đừng dùng|over|và không dùng|đừng dùng|không được dùng|không bao giờ dùng|không chạy|do not use|don't use|and not|and never|cấm dùng|cấm|không sử dụng"),
    ("butuse", "mà dùng|mà phải dùng|mà hãy dùng|hãy dùng|chỉ dùng|phải dùng|luôn dùng|dùng|use|always use|only use|use only|but use|mà chỉ dùng|thay bằng|thay vào đó dùng|thay vào đó hãy dùng|instead use|please use|mà|chạy|hãy chạy|chỉ chạy|phải chạy|mà chạy|mà phải chạy|mà hãy chạy|thay vào đó chạy|thay vào đó hãy chạy|run|just run|only run|but run|always run|instead run|please run"),
    ("insteadtail", "instead|thay thế|thay vào đó|để thay thế|cho tôi|only|thôi|để cài gói|để quản lý gói|để cài package|for package management|as the package manager|as package manager|làm trình quản lý gói|to manage packages|to install packages|for everything"),
    ("done", "khi xong|khi hoàn thành|khi hoàn tất|khi kết thúc|khi báo xong|khi báo hoàn thành|khi nói xong|khi nói là xong|khi trả lời|khi bàn giao|khi báo cáo|khi kết luận|khi nói đã xong|finishing|you finish|completing|completing a task|completing the task|completion|you're done|you are done|saying you're done|saying it's done|saying done|declaring success|declaring done|declaring the task done|the end|responding|reporting|you report|ending|ending the turn|considering the task done|considering the task complete|claiming done|claiming success|marking the task complete"),
    ("changed", "khi sửa code|khi sửa mã|khi sửa file|khi sửa tệp|khi sửa xong|khi sửa|khi thay đổi code|khi thay đổi|khi viết code|khi chỉnh sửa code|khi chỉnh sửa|mỗi lần sửa code|mỗi lần sửa|mỗi lần thay đổi|mỗi thay đổi|mỗi khi sửa code|mỗi khi sửa|thay đổi code|sửa xong|sửa code xong|làm xong|code xong|viết code xong|making changes|making code changes|any change|any changes|every change|each change|every edit|each edit|code changes|changes|changing code|editing code|editing files|editing|modifying code|modifying files|you change code|you edit code|you make changes|any code change|every code change"),
    ("runv", "chạy lệnh|chạy lại|chạy|run|running|execute|thực thi|gọi|kiểm tra bằng|check with|verify with"),
    ("passed", "qua hết|qua|pass hết|pass|passes|passing|xanh|chạy qua|đã qua|đã pass|thành công|đạt|have passed|has passed|are green|is green|passed|chưa qua|chưa pass|chưa chạy qua|chưa chạy|không qua|fail|failing|không chạy"),
    ("discount", "giảm giá|chiết khấu|khuyến mãi|ưu đãi|discount|discounts|discounts of|mức giảm giá|mức giảm|mức chiết khấu|giảm|a discount|discounts of more than|giving discounts|give discounts|giảm cho khách|offer discounts|offer a discount"),
    ("ofwhat", "cho khách|cho khách hàng|cho mỗi đơn|mỗi đơn|trên mỗi đơn|cho bất kỳ đơn nào|cho bất kỳ đơn hàng nào|cho bất cứ đơn nào|cho bất kỳ ai|cho bất kỳ khách nào|cho mọi đơn|cho mọi khách|cho một đơn|for anyone|for any customer|for any order|on any order|to anyone|trên giá niêm yết|so với giá niêm yết|trên giá bán|trên tổng đơn|trên hoá đơn|trên một đơn|per order|for customers|off the list price|off list price|off|of the list price"),
    ("more", "quá|hơn|trên|vượt quá|nhiều hơn|more than|over|above|exceeding|beyond|of more than|greater than|higher than|larger than|bigger than|longer than|exceed|exceeds|cao hơn|lớn hơn|dài hơn|dài quá"),
    ("filenoun", "file|files|tệp|mỗi file|mỗi tệp|một file|file code|file mã nguồn|each file|every file|a file|source files|code files|no file|any file|các file"),
    ("lines", "dòng|dòng code|lines|lines of code|dòng mã|loc"),
    ("commitmsg", "commit message|commit messages|nội dung commit|mô tả commit|tin nhắn commit|thông điệp commit|message commit|message của commit|commit|commits|git commit messages|viết commit message|viết commit"),
    ("commentnoun", "comment|comments|chú thích|code comments|comment trong code|chú thích trong code|comment code|chú thích code|comments in code|ghi chú trong code"),
    ("conventional", "conventional commits|conventional commit|chuẩn conventional commits|chuẩn conventional commit|conventional commits format|conventional commit format|the conventional commits format|the conventional commits specification|kiểu conventional commits|định dạng conventional commits"),
    ("follow", "theo chuẩn|theo|dùng|sử dụng|tuân theo|đúng chuẩn|đúng|use|follow|using|following|in|viết theo|ở dạng|with|theo kiểu|theo định dạng"),
    ("testnoun", "test|tests|unit test|unit tests|bộ test|kiểm thử|the tests|the test suite|test suite|all tests|all the tests|toàn bộ test|tất cả test|test case|test cases|your tests"),
];

/// A piece of a form.
enum El {
    Words(Vec<Vec<Kw>>),
    Slot(Slot),
    Opt(Box<El>),
    Many(Box<El>),
}

type Slot = fn(&Cx, usize) -> Vec<(Cap, usize)>;

/// What a slot caught.
#[derive(Debug, Clone, PartialEq)]
enum Cap {
    Checks(Vec<Check>),
    /// Commands, paths, quotations, branches.
    Texts(Vec<String>),
    Number(f64, bool),
    Unit(Unit),
    Lang(Lang),
    Where(Place, Vec<String>),
    /// A sign that only stands between.
    Nothing,
    /// The owner decides: by asking for it (`true`), or when asked.
    Ask(bool),
}

/// What a form came to.
#[derive(Debug, Clone, PartialEq, Default)]
struct Out {
    checks: Vec<Check>,
    place: Place,
    globs: Vec<String>,
    /// The owner's own request for it lifts it.
    spared: bool,
    /// Commands named as the way to go.
    instead: String,
    /// The words behind it let something out again.
    let_out: bool,
}

type Caps<'a> = &'a [Cap];

fn texts(c: Caps, n: usize) -> Vec<String> {
    c.iter().filter_map(|c| if let Cap::Texts(t) = c { Some(t.clone()) } else { None }).nth(n).unwrap_or_default()
}

fn acts(c: Caps) -> Vec<Check> {
    c.iter().filter_map(|c| if let Cap::Checks(v) = c { Some(v.clone()) } else { None }).flatten().collect()
}

fn number(c: Caps) -> Option<(f64, bool)> {
    c.iter().find_map(|c| if let Cap::Number(n, p) = c { Some((*n, *p)) } else { None })
}

fn place_of(c: Caps) -> (Place, Vec<String>) {
    c.iter().find_map(|c| if let Cap::Where(p, g) = c { Some((*p, g.clone())) } else { None }).unwrap_or_default()
}

fn out(checks: Vec<Check>, c: Caps) -> Option<Out> {
    let (place, mut globs) = place_of(c);
    // "… vào package.json": that is where libraries are listed, no place that
    // bounds the ban. (`npm install` writes there, too.)
    let renews = |c: &Check| matches!(c, Check::Command { pattern, .. } if RENEWS.contains(&pattern.as_str()));
    if checks.iter().all(|c| matches!(c, Check::Dependency | Check::Install(_)) || renews(c)) {
        globs.retain(|g| super::actions::libraries(g, "{}").is_none());
    }
    if in_no_folder(&checks, &globs) {
        return None;
    }
    (!checks.is_empty()).then(|| Out { checks, place, globs, ..Default::default() })
}

/// A command runs in a folder. Bounded by files ("Không chạy prettier trong file .md")
/// such a ban would never stop one, so that is told.
fn in_no_folder(checks: &[Check], globs: &[String]) -> bool {
    !globs.is_empty() && globs.iter().all(|g| names_files(g)) && checks.iter().any(|c| matches!(c, Check::Command { .. }))
}

/// Whether a pattern names files and no folder: "KhachHang.csv", "*.xlsx", "README.*".
fn names_files(p: &str) -> bool {
    let last = p.rsplit(['/', '\\']).next().unwrap_or(p).to_lowercase();
    let known = matches!(last.trim_end_matches(".*"), "readme" | "changelog" | "license" | "licence" | "notice" | "contributing" | "makefile" | "dockerfile" | "todo" | "procfile" | "gemfile" | "jenkinsfile");
    known || last.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e))
}

struct Form {
    els: Vec<El>,
    build: fn(Caps) -> Option<Out>,
}

fn slot_named(name: &str) -> Slot {
    match name {
        "acts" => acts_at,
        "cmds" => known_commands_at,
        "anycmds" => any_commands_at,
        "shellcmds" => shell_commands_at,
        "paths" => paths_at,
        "verbs" => verbs_at,
        "parts" => participles_at,
        "quotes" => quotes_at,
        "words" => words_at,
        "quote" => quote_at,
        "bans" => bans_at,
        "branches" => branches_at,
        "tools" => tools_at,
        "num" => number_at,
        "unit" => unit_at,
        "lang" => lang_at,
        "in" => in_at,
        "globs" => globs_at,
        "asktail" => asktail_at,
        "asked" => asked_at,
        "checks" => checks_at,
        "sep" => sep_at,
        "dashsign" => dash_sign_at,
        "flags" => flags_at,
        "some" => some_at,
        "open" => open_at,
        "brings" => brings_at,
        "takes" => takes_at,
        other => panic!("no slot named {other}"),
    }
}

/// Reads a form: words, `(a|b c)`, `{group}`, `<slot>`; `?` behind one means
/// it may be missing, `*` that it may come several times.
fn form(pattern: &str) -> Vec<El> {
    let mut els = Vec::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let close = match c {
            '(' => ')',
            '{' => '}',
            '<' => '>',
            _ => ' ',
        };
        let end = if close == ' ' {
            (i..chars.len()).find(|j| chars[*j].is_whitespace()).unwrap_or(chars.len())
        } else {
            (i..chars.len()).find(|j| chars[*j] == close).unwrap_or_else(|| panic!("unclosed {c} in {pattern}"))
        };
        let (el, mut next) = match c {
            '(' => (El::Words(alternatives(&chars[i + 1..end].iter().collect::<String>())), end + 1),
            '{' => {
                let name: String = chars[i + 1..end].iter().collect();
                let (_, words) = GROUPS.iter().find(|(n, _)| *n == name).unwrap_or_else(|| panic!("no group named {name}"));
                (El::Words(alternatives(words)), end + 1)
            }
            '<' => (El::Slot(slot_named(&chars[i + 1..end].iter().collect::<String>())), end + 1),
            _ => {
                // `git?`: the mark is not part of the word.
                let end = if end - i > 1 && matches!(chars[end - 1], '?' | '*') { end - 1 } else { end };
                let w: String = chars[i..end].iter().collect();
                (El::Words(alternatives(&w)), end)
            }
        };
        let el = match chars.get(next) {
            Some('?') => {
                next += 1;
                El::Opt(Box::new(el))
            }
            Some('*') => {
                next += 1;
                El::Many(Box::new(el))
            }
            _ => el,
        };
        els.push(el);
        i = next;
    }
    els
}

/// Every way the piece can stand at `at`: where it ends and what it caught.
fn piece(el: &El, cx: &Cx, at: usize) -> Vec<(usize, Vec<Cap>)> {
    match el {
        El::Opt(inner) => {
            let mut all = piece(inner, cx, at);
            all.push((at, Vec::new()));
            all
        }
        El::Many(inner) => {
            let mut all = vec![(at, Vec::new())];
            let mut open = vec![(at, Vec::new())];
            while let Some((from, caps)) = open.pop() {
                for (end, more) in piece(inner, cx, from) {
                    if end > from && all.len() < 40 && !all.iter().any(|(e, _)| *e == end) {
                        let caps: Vec<Cap> = caps.iter().cloned().chain(more).collect();
                        all.push((end, caps.clone()));
                        open.push((end, caps));
                    }
                }
            }
            all.sort_by_key(|(e, _)| std::cmp::Reverse(*e));
            all
        }
        _ => {
            // Words that say nothing may stand in front.
            let mut from = at;
            loop {
                let found: Vec<(usize, Vec<Cap>)> = match el {
                    El::Words(alts) => alts.iter().filter_map(|a| cx.seq(a, from)).map(|e| (e, Vec::new())).collect(),
                    El::Slot(s) => s(cx, from).into_iter().map(|(c, e)| (e, vec![c])).collect(),
                    _ => Vec::new(),
                };
                if !found.is_empty() {
                    return found;
                }
                match cx.filler(from) {
                    Some(next) if from - at < 6 => from = next,
                    _ => return Vec::new(),
                }
            }
        }
    }
}

/// Every way `els` can stand from `at` on.
fn ways(els: &[El], cx: &Cx, at: usize) -> Vec<(usize, Vec<Cap>)> {
    let mut open: Vec<(usize, Vec<Cap>)> = vec![(at, Vec::new())];
    for el in els {
        let mut next: Vec<(usize, Vec<Cap>)> = Vec::new();
        for (from, caps) in &open {
            for (end, more) in piece(el, cx, *from) {
                let caps: Vec<Cap> = caps.iter().cloned().chain(more).collect();
                if next.len() < 200 && !next.iter().any(|(e, c)| *e == end && *c == caps) {
                    next.push((end, caps));
                }
            }
        }
        if next.is_empty() {
            return Vec::new();
        }
        open = next;
    }
    open.sort_by_key(|(e, _)| std::cmp::Reverse(*e));
    open
}

/// What may still stand behind a sentence that was understood: words that say
/// nothing, a reason, a remark. Nothing that names a condition.
fn harmless(cx: &Cx, mut at: usize) -> bool {
    loop {
        match cx.toks.get(at) {
            None => return true,
            // ")" closes a remark the form itself has read: "không dùng npm (dùng pnpm)".
            Some(Tok::Sep('.' | '!' | '…' | ')' | ';')) => at += 1,
            Some(Tok::Sep('(')) => {
                let Some(end) = (at..cx.toks.len()).find(|i| cx.sep(*i) == Some(')')) else { return false };
                let inside = Cx::with(&cx.toks[at + 1..end], cx.marked);
                // "(optional)", "(cấm)", "(dùng cũng được)", "(trong email)".
                set!(TAKES_BACK, "optional|tuỳ|tuỳ chọn|tuỳ lúc|tuỳ ý|không bắt buộc|không cần|nếu muốn|nếu thích|cũng được|cũng ok|vẫn được|thỉnh thoảng|đôi khi|cấm|sometimes|not required|not mandatory|if you like|is fine|is ok|allowed|recommended|suggested|nên|gợi ý");
                set!(BOUNDS, "trong|ngoài|chỉ|ở|riêng|in|outside|on|only|within|inside|for");
                if CONDITION.within(&inside, 0) || EXAMPLE.within(&inside, 0) || EXAMPLE_ALONE.within(&inside, 0) {
                    return false;
                }
                // (What lets something out by name is weighed later on.)
                if (TAKES_BACK.within(&inside, 0) || BOUNDS.at(&inside, 0).is_some()) && except::Exception::read(&inside).is_none() {
                    return false;
                }
                at = end + 1;
            }
            // A reason, up to the end: "…, vì dự án dùng pnpm".
            Some(Tok::Sep(',' | '-' | '—' | ':')) => {
                set!(AND_SO_ON, "v.v|vv|vân vân|etc|and so on|and the like");
                let next = at + 1;
                if let Some(e) = AND_SO_ON.at(cx, next).or_else(|| NO_MATTER.at(cx, next)) {
                    at = e;
                    continue;
                }
                let dash = matches!(cx.sep(at), Some('-' | '—'));
                let modal = NEG.at(cx, next).is_some() || POS.at(cx, next).is_some() || ONLY.at(cx, next).is_some();
                return (REASON.at(cx, next).is_some() || dash) && !modal && !CONDITION.within(cx, next);
            }
            Some(_) => {
                if REASON.at(cx, at).is_some() {
                    return !CONDITION.within(cx, at + 1);
                }
                set!(BUT, "trừ|ngoại trừ|trừ phi|trừ khi|nhưng|unless|except|but");
                if EVEN.at(cx, at).is_some() {
                    return !BUT.within(cx, at + 1);
                }
                match FILLER.at(cx, at) {
                    Some(next) => at = next,
                    None => return false,
                }
            }
        }
    }
}

fn group(name: &str) -> &'static str {
    GROUPS.iter().find(|(n, _)| *n == name).map(|(_, w)| *w).unwrap_or_else(|| panic!("no group named {name}"))
}

static NEG: LazyLock<Set> = LazyLock::new(|| Set::new(group("neg")));
static POS: LazyLock<Set> = LazyLock::new(|| Set::new(group("pos")));
static ONLY: LazyLock<Set> = LazyLock::new(|| Set::new(group("only")));
static ASKV: LazyLock<Set> = LazyLock::new(|| Set::new(group("askv")));

// ------------------------------------------------------------------- slots

/// "a, b và c": where the next thing of a list begins.
fn join(cx: &Cx, at: usize) -> Option<usize> {
    set!(AND, "và|hoặc|hay|or|and|nor|lẫn|cũng như|cũng không|hay là|hoặc là|cùng với|as well as");
    let mut i = at;
    loop {
        if matches!(cx.sep(i), Some(',' | '/')) {
            i += 1;
        } else if let Some(e) = AND.at(cx, i) {
            i = e;
        } else {
            break;
        }
    }
    (i > at).then_some(i)
}

/// Lists of what `one` finds, every length, the longest first.
fn listed<T: Clone>(cx: &Cx, at: usize, one: impl Fn(&Cx, usize) -> Option<(Vec<T>, usize)>) -> Vec<(Vec<T>, usize)> {
    let Some((mut all, mut end)) = one(cx, at) else { return Vec::new() };
    let mut out = vec![(all.clone(), end)];
    while let Some((more, e)) = join(cx, end).and_then(|n| one(cx, n)) {
        all.extend(more);
        end = e;
        out.push((all.clone(), end));
        if out.len() > 30 {
            break;
        }
    }
    out.reverse();
    out
}

fn text_list(cx: &Cx, at: usize, one: impl Fn(&Cx, usize) -> Option<(Vec<String>, usize)>) -> Vec<(Cap, usize)> {
    listed(cx, at, one).into_iter().map(|(t, e)| (Cap::Texts(t), e)).collect()
}

/// Programs that are nothing but a program, also without quotation marks.
const PROGRAMS: &[&str] = &[
    "git", "npm", "npx", "pnpm", "pnpx", "yarn", "bun", "bunx", "deno", "cargo", "rustup", "python", "python3", "pip", "pip3", "pipx", "uv", "poetry", "conda", "docker", "docker-compose", "podman", "kubectl", "helm", "terraform", "aws", "gcloud", "dotnet",
    "mvn", "gradle", "cmake", "rm", "del", "rmdir", "rd", "remove-item", "shutdown", "reboot", "curl", "wget", "ssh", "scp", "rsync", "sudo", "chmod", "chown", "taskkill", "pkill", "killall", "regedit", "netsh", "diskpart", "powershell", "pwsh", "wsl",
    "winget", "choco", "scoop", "apt", "apt-get", "brew", "yum", "dnf", "pacman", "gh", "glab", "vercel", "netlify", "firebase", "supabase", "wrangler", "heroku", "flyctl", "prisma", "psql", "mysql", "sqlite3", "mongosh", "redis-cli", "ffmpeg", "eslint",
    "prettier", "jest", "vitest", "pytest", "mypy", "ruff", "tsc", "vite", "webpack", "turbo", "nx", "composer", "gem", "bundle", "rails", "adb", "flutter", "xcodebuild", "systemctl", "crontab", "schtasks", "msiexec", "robocopy", "xcopy", "takeown", "icacls",
    "bcdedit", "vssadmin", "invoke-expression", "iex", "stop-process", "restart-computer", "stop-computer", "format-volume",
];
/// Words that are a program only with what follows it.
const MAYBE: &[&str] = &["go", "node", "make", "format", "kill", "reg", "net", "cmd", "bash", "az", "fly", "php", "ruby", "java", "dart", "swift"];

/// What may follow a program without quotation marks.
const SUBS: &[(&str, &[&str])] = &[
    ("git", &["status", "diff", "log", "show", "blame", "ls-files", "push", "pull", "commit", "merge", "rebase", "reset", "checkout", "clean", "stash", "tag", "branch", "add", "rm", "mv", "clone", "fetch", "restore", "revert", "cherry-pick", "switch", "config", "submodule", "gc", "filter-branch", "filter-repo", "init", "remote", "reflog"]),
    ("npm", &["install", "i", "ci", "add", "remove", "uninstall", "update", "upgrade", "run", "test", "start", "publish", "exec", "init", "link", "audit", "version", "login", "build", "dev", "fund", "dedupe"]),
    ("pnpm", &["install", "i", "add", "remove", "uninstall", "update", "upgrade", "run", "test", "start", "publish", "exec", "dlx", "build", "dev", "init"]),
    ("yarn", &["install", "add", "remove", "upgrade", "run", "test", "start", "publish", "dlx", "build", "dev", "init"]),
    ("bun", &["install", "i", "add", "remove", "update", "run", "test", "build", "dev", "publish", "x", "init"]),
    ("cargo", &["build", "run", "test", "check", "clippy", "fmt", "clean", "publish", "add", "remove", "update", "install", "bench", "doc", "fix", "yank"]),
    ("pip", &["install", "uninstall", "download", "freeze"]),
    ("pip3", &["install", "uninstall"]),
    ("uv", &["add", "sync", "run", "remove", "lock", "pip", "tool", "publish"]),
    ("poetry", &["add", "install", "run", "remove", "update", "publish", "lock"]),
    ("conda", &["install", "remove", "update", "create", "env"]),
    ("docker", &["run", "build", "push", "pull", "rm", "rmi", "stop", "kill", "prune", "system", "compose", "exec", "up", "down", "volume", "image", "container", "restart", "start"]),
    ("docker-compose", &["up", "down", "build", "restart", "stop", "rm", "run", "exec"]),
    ("kubectl", &["apply", "delete", "create", "edit", "exec", "scale", "rollout", "patch", "drain", "cordon", "replace"]),
    ("helm", &["install", "upgrade", "uninstall", "rollback"]),
    ("terraform", &["apply", "destroy", "plan", "init", "import", "taint"]),
    ("gh", &["pr", "issue", "repo", "release", "create", "merge", "delete", "close", "workflow", "run", "auth", "secret"]),
    ("go", &["run", "build", "test", "get", "mod", "install", "vet", "fmt", "generate", "tidy"]),
    ("dotnet", &["run", "build", "test", "publish", "add", "package", "restore", "clean", "ef", "database", "update", "drop", "nuget", "push"]),
    ("prisma", &["migrate", "reset", "deploy", "db", "push", "generate", "dev"]),
    ("npx", &["prisma", "create-react-app", "eslint", "prettier", "tsc", "vitest", "jest"]),
    ("vercel", &["deploy", "--prod", "rm", "env"]),
    ("netlify", &["deploy"]),
    ("firebase", &["deploy", "init"]),
    ("supabase", &["db", "push", "reset", "migration", "functions", "deploy"]),
    ("wrangler", &["deploy", "publish", "delete"]),
    ("sudo", &["rm", "apt", "apt-get", "npm", "pip"]),
    ("systemctl", &["stop", "restart", "disable", "start", "enable"]),
    ("composer", &["install", "update", "require", "remove"]),
    ("rails", &["db:migrate", "db:drop", "db:reset", "server"]),
    ("brew", &["install", "uninstall", "upgrade"]),
    ("winget", &["install", "uninstall", "upgrade"]),
    ("choco", &["install", "uninstall", "upgrade"]),
    ("scoop", &["install", "uninstall"]),
    ("apt", &["install", "remove", "purge", "upgrade"]),
    ("apt-get", &["install", "remove", "purge", "upgrade"]),
    ("make", &["install", "deploy", "clean"]),
    ("reg", &["add", "delete", "import"]),
    ("net", &["user", "stop", "start"]),
    ("format", &["c:", "d:", "e:"]),
];

/// The words of a command written without quotation marks, from its program on.
fn plain_command(cx: &Cx, at: usize) -> Option<(Vec<String>, usize)> {
    let w = cx.toks.get(at)?.word()?;
    // npm/yarn/pnpm
    if w.low.contains('/') && w.low.split('/').all(|p| PROGRAMS.contains(&p)) {
        return Some((w.low.split('/').map(str::to_string).collect(), at + 1));
    }
    let known = PROGRAMS.contains(&w.low.as_str());
    if !known && !MAYBE.contains(&w.low.as_str()) {
        return None;
    }
    let mut parts = vec![w.raw.clone()];
    let mut i = at + 1;
    let subs = SUBS.iter().find(|(p, _)| *p == w.low).map(|(_, s)| *s).unwrap_or(&[]);
    while let Some(n) = cx.toks.get(i).and_then(Tok::word) {
        let option = n.raw.starts_with('-') && n.raw.len() > 1 || n.raw.starts_with('/') && n.raw.len() == 2;
        let script = parts.last().is_some_and(|p| p == "run") && n.raw.is_ascii() && n.raw.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_')) && n.raw.contains([':', '-']) || parts.last().is_some_and(|p| p == "run") && matches!(n.low.as_str(), "build" | "dev" | "test" | "lint" | "deploy" | "start" | "format" | "migrate" | "check" | "typecheck");
        // `git add .` (A `*` would stand for anything, and stop every `git add`.)
        let here = parts.len() > 1 && matches!(n.raw.as_str(), "." | "./");
        if !(option || script || here || subs.contains(&n.low.as_str())) {
            break;
        }
        parts.push(n.raw.clone());
        i += 1;
    }
    // `uv run pytest`, `python -m pytest`: what a launcher starts belongs to it.
    let starts = |n: &str| {
        let words: Vec<&str> = parts.iter().map(String::as_str).chain([n]).collect();
        crate::coding::launchers::start(&words).is_some_and(|s| s.at == parts.len())
    };
    if cx.toks.get(i).and_then(Tok::word).is_some_and(|n| starts(&n.raw)) {
        if let Some((behind, end)) = plain_command(cx, i).filter(|(c, _)| c.len() == 1) {
            return Some((vec![format!("{} {}", parts.join(" "), behind[0])], end));
        }
    }
    (known || parts.len() > 1).then(|| (vec![parts.join(" ")], i))
}

/// A command in quotation marks without the prompt in front of it.
fn quoted_command(t: &str) -> Option<String> {
    let t = t.trim().trim_start_matches("$ ").trim_start_matches("> ").trim();
    (!t.is_empty() && t.chars().next().is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '*' | '-' | '&' | ':'))).then(|| t.to_string())
}

fn known_program(t: &str) -> bool {
    let first = t.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let first = first.trim_end_matches(".exe");
    PROGRAMS.contains(&first) || MAYBE.contains(&first)
}

fn known_commands_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    text_list(cx, at, |cx, at| match cx.toks.get(at)? {
        Tok::Lit(t, _) => quoted_command(t).filter(|t| known_program(t) || entries::with_switch(t)).map(|t| (vec![t], at + 1)),
        // "deploy.sh", "scripts/deploy.ps1"
        Tok::Word(w) if [".sh", ".bat", ".cmd", ".ps1", ".exe"].iter().any(|e| w.low.len() > e.len() && w.low.ends_with(e)) && path_like(&w.raw) => Some((vec![w.raw.clone()], at + 1)),
        // "file deploy.sh", "the script `migrate.py`"
        _ => {
            set!(SCRIPT, "file|tệp|tệp tin|tập tin|script|file script|the file|the script|kịch bản|chương trình|the program");
            const RUN: &[&str] = &[".sh", ".bat", ".cmd", ".ps1", ".exe", ".py", ".js", ".mjs", ".cjs", ".ts", ".rb", ".php", ".pl", ".vbs", ".ahk"];
            let named = SCRIPT.at(cx, at).and_then(|e| {
                let name = match cx.toks.get(e)? {
                    Tok::Lit(t, _) => t.trim(),
                    Tok::Word(w) => w.raw.as_str(),
                    Tok::Sep(_) => return None,
                };
                let low = name.to_lowercase();
                (!name.contains(char::is_whitespace) && RUN.iter().any(|x| low.len() > x.len() && low.ends_with(x)) && path_like(name)).then(|| (vec![name.to_string()], e + 1))
            });
            named.or_else(|| plain_command(cx, at))
        }
    })
}

fn any_commands_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    text_list(cx, at, |cx, at| match cx.toks.get(at)? {
        Tok::Lit(t, _) => quoted_command(t).map(|t| (vec![t], at + 1)),
        _ => plain_command(cx, at),
    })
}

/// "Chỉ chạy ls, cat và git status.": alone these are commands only there.
fn shell_commands_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    const WORDS: &[&str] = &["ls", "dir", "cat", "pwd", "grep", "rg", "find", "tree", "echo", "cd", "type", "head", "tail", "wc", "which", "where"];
    text_list(cx, at, |cx, at| match cx.toks.get(at)? {
        Tok::Lit(t, _) => quoted_command(t).map(|t| (vec![t], at + 1)),
        Tok::Word(w) if WORDS.contains(&w.low.as_str()) && cx.toks.get(at + 1).is_none_or(|t| matches!(t, Tok::Sep(_)) || t.word().is_some_and(|w| matches!(w.low.as_str(), "và" | "and" | HOAC | "or" | "hay"))) => Some((vec![w.low.clone()], at + 1)),
        _ => plain_command(cx, at),
    })
}

const EXTS: &[&str] = &[
    "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "vue", "svelte", "rs", "py", "go", "java", "kt", "cs", "c", "cpp", "h", "hpp", "swift", "dart", "rb", "php", "lua", "sql", "sh", "ps1", "bat", "cmd", "css", "scss", "less", "html", "xml", "json", "jsonc",
    "yaml", "yml", "toml", "ini", "cfg", "conf", "md", "mdx", "txt", "csv", "tsv", "xlsx", "xls", "docx", "doc", "pptx", "pdf", "png", "jpg", "jpeg", "svg", "gif", "webp", "ico", "lock", "env", "pem", "key", "pfx", "p12", "crt", "db", "sqlite", "sqlite3",
    "log", "exe", "dll", "zip", "proto", "graphql", "tf", "tfvars", "gradle", "properties", "csproj", "sln", "ipynb", "snap", "map", "bak", "kts", "prisma", "psm1", "psd1", "vbs", "vba", "hbs", "ejs", "pug", "twig", "styl", "sass", "coffee", "scala", "groovy",
    "jsonl", "ndjson", "json5", "plist", "resx", "xaml", "razor", "cshtml", "vbproj", "fsproj", "nuspec", "hcl", "htm", "xhtml", "rst", "adoc", "rmd", "wasm", "parquet", "gguf", "safetensors", "onnx", "xlsm", "xlsb", "xltx", "xltm", "ppt", "pptm", "ppsx", "docm", "dotx", "rtf", "odt",
    "ods", "odp", "epub", "mobi", "accdb", "mdb", "eml", "pst", "ost", "vcf", "ics", "mp4", "mov", "avi", "mkv", "webm", "m4v", "wmv", "flv", "mp3", "wav", "m4a", "flac", "ogg", "aac", "wma", "srt", "vtt", "psd", "psb", "eps", "indd", "prproj", "aep", "blend", "stl", "dwg", "dxf", "skp",
    "cdr", "xcf", "bmp", "tif", "tiff", "heic", "avif", "ttf", "otf", "woff", "woff2", "rar", "7z", "tar", "gz", "tgz", "bz2", "iso", "msi", "msix", "apk", "aab", "ipa", "jar", "deb", "rpm", "dmg", "cer", "asc", "gpg", "kdbx", "jks", "keystore",
];
/// Names that begin with a dot and are as short as an ending: `.husky` is a
/// folder, `.psd` every such file.
const DOTTED: &[&str] = &[
    "env", "git", "next", "nuxt", "venv", "cache", "husky", "idea", "ssh", "aws", "azure", "kube", "m2", "nvm", "npm", "yarn", "pnpm", "svn", "hg", "tox", "nox", "eggs", "vs", "expo", "cargo", "babel", "swc", "turbo", "codex", "qwen", "agent", "aider", "gem", "bun", "deno", "gnupg", "local",
    "conda", "nuget", "vite", "dart", "pub", "trash", "vim", "zed", "roo", "kiro", "cline", "trae", "junie", "devin", "ruff", "mypy", "buck", "bazel", "pytest", "sass-cache",
];
const FILE_NAMES: &[&str] = &["dockerfile", "makefile", "license", "readme", "changelog", "gemfile", "procfile", "jenkinsfile", "codeowners", "vagrantfile"];
/// Of these, those that go by several endings: README.md, LICENSE.txt.
const WITH_ENDING: &[&str] = &["license", "readme", "changelog"];
const FOLDERS: &[&str] = &["node_modules", "dist", "__pycache__", "site-packages", "vendor", "migrations", ".git", ".github", ".vscode", ".idea", "legacy", "generated"];
/// Folders a path usually begins with: `src/app` is one, "UI/UX" is not.
const ROOTS: &[&str] = &[
    "src", "app", "apps", "lib", "libs", "package", "packages", "crates", "test", "tests", "doc", "docs", "public", "static", "assets", "config", "configs", "script", "scripts", "server", "client", "web", "api", "backend", "frontend", "components", "pages", "routes",
    "models", "controllers", "services", "utils", "helpers", "types", "styles", "data", "build", "bin", "cmd", "internal", "pkg", "db", "resources", "templates", "views", "examples", "tools", "infra", "core", "common", "shared", "modules", "plugins", "features",
];
/// Names that end like a file and are none.
const PRODUCTS: &[&str] = &[
    "next.js", "node.js", "vue.js", "nuxt.js", "react.js", "express.js", "three.js", "d3.js", "chart.js", "angular.js", "alpine.js", "ember.js", "backbone.js", "moment.js", "discord.js", "nest.js", "p5.js", "ethers.js", "web3.js", "tensorflow.js", "video.js",
];

/// "CI/CD", "try/catch", "Zalo/Facebook": two words with a stroke between
/// them, not the path of a file.
fn is_pair(raw: &str) -> bool {
    let t = raw.trim_start_matches("./");
    if !t.contains('/') || t.starts_with(['.', '/', '~', '%', '$', '@']) || t.ends_with('/') || t.contains(['\\', '*', ':']) {
        return false;
    }
    let parts: Vec<&str> = t.split('/').collect();
    let sides = ["frontend", "backend", "client", "server", "web", "api"];
    if parts.len() == 2 && parts.iter().all(|p| sides.contains(p)) {
        return true;
    }
    // `KeToan/2026`, but not `Q4/2026`.
    let year = |p: &str| p.len() == 4 && (p.starts_with("19") || p.starts_with("20")) && p.bytes().all(|b| b.is_ascii_digit());
    if parts.len() == 2 && parts.iter().any(|p| year(p)) && parts.iter().any(|p| p.chars().filter(|c| c.is_alphabetic()).count() > 2) {
        return false;
    }
    let last = parts.last().copied().unwrap_or("").to_lowercase();
    let file = last.starts_with('.') || last.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e));
    !(file || ROOTS.contains(&parts[0]) || parts.iter().any(|p| FOLDERS.contains(&p.to_lowercase().as_str())))
}

/// How a file or folder is written as a pattern.
pub(super) fn as_pattern(t: &str) -> Option<String> {
    let t = t.trim().trim_start_matches("./").trim_start_matches(".\\");
    if t.is_empty() || t.contains("://") || t.contains(['(', ')', '{', '}', '=', ';', '<', '>', '|', '"', '`', '?', '!', ',']) {
        return None;
    }
    // ".md", ".xlsx": every such file. ".env" is a file.
    if let Some(e) = t.strip_prefix('.') {
        // Of an ending nobody here knows (".psb") the same is true.
        let low = e.to_ascii_lowercase();
        let short = (1..=5).contains(&low.len()) && low.chars().all(|c| c.is_ascii_alphanumeric()) && low.contains(|c: char| c.is_ascii_alphabetic());
        if (EXTS.contains(&low.as_str()) || short) && !DOTTED.contains(&low.as_str()) && !low.ends_with("rc") {
            return Some(format!("*.{e}"));
        }
    }
    Some(t.to_string())
}

/// The patterns of a file or folder's name: a README is README.md most often,
/// and a long name with a dot (".drawio", ".service") an ending or a file.
pub(super) fn patterns_of(t: &str) -> Option<Vec<String>> {
    let p = as_pattern(t)?;
    let low = p.to_lowercase();
    let more = if WITH_ENDING.contains(&low.as_str()) {
        Some(format!("{p}.*"))
    } else {
        low.strip_prefix('.').filter(|e| (6..=14).contains(&e.len()) && e.chars().all(|c| c.is_ascii_alphanumeric()) && !DOTTED.contains(e) && !e.ends_with("rc") && !e.ends_with("ignore")).map(|_| format!("*{p}"))
    };
    Some(std::iter::once(p).chain(more).collect())
}

/// Files owners name by their program or their language: "file Excel".
fn kind_of(low: &str) -> Option<Vec<String>> {
    let l: &[&str] = match low {
        "excel" | "spreadsheet" | "spreadsheets" => &["*.xlsx", "*.xls", "*.xlsm"],
        "word" => &["*.docx", "*.doc"],
        "powerpoint" | "slide" | "slides" => &["*.pptx", "*.ppt"],
        "ảnh" | "image" | "images" | "picture" | "pictures" | "photo" | "photos" => &["*.png", "*.jpg", "*.jpeg", "*.gif", "*.webp", "*.bmp", "*.svg", "*.heic"],
        "video" | "videos" => &["*.mp4", "*.mov", "*.avi", "*.mkv", "*.webm"],
        "audio" => &["*.mp3", "*.wav", "*.m4a"],
        "env" => &[".env"],
        _ => return language_globs(low).or_else(|| EXTS.contains(&low).then(|| vec![format!("*.{low}")])),
    };
    Some(l.iter().map(|s| s.to_string()).collect())
}

fn path_like(raw: &str) -> bool {
    let low = raw.to_lowercase();
    if raw.starts_with('-') || raw.contains("://") || PRODUCTS.contains(&low.as_str()) || is_pair(raw) {
        return false;
    }
    let ext = low.rsplit_once('.').is_some_and(|(stem, e)| !stem.ends_with('.') && EXTS.contains(&e));
    raw.contains(['/', '\\', '*']) && raw.chars().any(char::is_alphanumeric) || raw.len() > 1 && raw.starts_with('.') && raw[1..].starts_with(|c: char| c.is_ascii_alphanumeric()) || ext || FILE_NAMES.contains(&low.as_str()) || FOLDERS.contains(&low.as_str())
}

/// Files with tests, as the common languages and tools name them.
const TEST_FILES: &[&str] = &[
    "test/**", "tests/**", "__tests__/**", "*.test.*", "*.spec.*", "*.cy.*", "*_test.*", "test_*.*", "*_spec.*", "tests.py", "conftest.py", "test.js", "test.ts", "test.py", "e2e/**", "cypress/**", "*.tests/**",
    // (`GiaTest.php`, not `latest.php`: see [`super::reach::WORD`].)
    "*\u{2}Test.java", "*\u{2}Tests.java", "*\u{2}Test.kt", "*\u{2}Test.php", "*\u{2}Test.swift", "*\u{2}Tests.swift", "*\u{2}Tests.cs", "*\u{2}Test.cs", "*\u{2}Spec.scala", "*\u{2}Spec.js", "*\u{2}Spec.ts",
];

/// Files owners name by what they are.
/// `folder`: "thư mục" stands in front of it.
fn named_files(cx: &Cx, at: usize, folder: bool) -> Option<(Vec<String>, usize)> {
    set!(LOCKS, "lockfile|lockfiles|lock file|lock files|file lock|tệp lock|the lockfile");
    set!(TESTS, "file test|files test|test files|test file|các file test|tệp test|tests|the tests|test|bộ test|unit tests|unit test|existing tests|test có sẵn|test hiện có");
    set!(MIGRATIONS, "file migration|file migrations|migration files|migration|migrations|migration cũ|existing migrations");
    set!(FOLDERS_NAMED, "folder|folders|directory|directories|dir");
    let list = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if let Some(e) = LOCKS.at(cx, at) {
        return Some((list(&["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lock", "bun.lockb", "Cargo.lock", "poetry.lock", "uv.lock", "composer.lock", "Gemfile.lock", "go.sum", "npm-shrinkwrap.json", "Pipfile.lock", "Podfile.lock", "pubspec.lock", "deno.lock", "mix.lock", "flake.lock", "packages.lock.json"]), e));
    }
    if let Some(e) = MIGRATIONS.at(cx, at) {
        return Some((list(&["migrations/**", "migration/**", "db/migrate/**", "alembic/versions/**"]), e));
    }
    if let Some(e) = TESTS.at(cx, at) {
        // "thư mục test", "the tests folder": that folder, however it spells itself.
        let behind = FOLDERS_NAMED.at(cx, e);
        if folder || behind.is_some() {
            return Some((list(&["test/**", "tests/**", "__tests__/**"]), behind.unwrap_or(e)));
        }
        return Some((list(TEST_FILES), e));
    }
    None
}

/// "the Old Files folder", "the Hợp đồng 2026 folder": in English the name
/// stands between these two words.
fn english_folder(cx: &Cx, at: usize) -> Option<(Vec<String>, usize)> {
    let raw = |i: usize| cx.toks.get(i).and_then(Tok::word).map(|w| w.raw.as_str());
    let from = raw(at).filter(|w| w.eq_ignore_ascii_case("the")).map(|_| at + 1)?;
    let to = (from + 2..=from + 6).find(|i| raw(*i).is_some_and(|w| matches!(w.to_ascii_lowercase().as_str(), "folder" | "directory")))?;
    let words: Vec<&str> = (from..to).map(raw).collect::<Option<_>>()?;
    let begins = words[0].chars().next().is_some_and(|c| c.is_uppercase() || c.is_ascii_digit() || !c.is_ascii());
    let plain = |w: &&str| matches!(*w, "in" | "the" | "of" | "and" | "or" | "files" | "file" | "any" | "all" | "to" | "from" | "with" | "for" | "under" | "inside" | "that" | "which");
    (begins && !words.iter().any(plain)).then(|| (vec![words.join(" ")], to + 1))
}

// What stands in front of the name of a file or a folder, and behind it.
set!(BEFORE, "nội dung file|nội dung của|nội dung trong|nội dung|số liệu trong|số liệu của|dữ liệu trong|dữ liệu của|contents of|content of|trong thư mục|trong|in|inside|under|within|bên trong|ở|vào|file|files|tệp tin|tệp|tập tin|thư mục|folder|folders|directory|directories|dir|the|các|mấy|mọi|tất cả|tất cả các|any|all|bất kỳ|anything in|anything inside|anything under|everything in|everything inside|everything under|mọi thứ trong|bất cứ thứ gì trong|gì trong|các thư mục|các file|những file|toàn bộ|file nào trong|files nào trong|tệp nào trong|tập tin nào trong|file nào ở trong|file nào thuộc|file gì trong|file bất kỳ trong|gì vào|any file in|any files in|any file inside|any files inside|any file under|any files under|whole|entire|existing");
set!(FOLDER, "thư mục|folder|folders|directory|directories|dir|các thư mục|trong thư mục");
set!(AFTER, "folder|folders|directory|directories|dir|file|files|và mọi thứ trong đó|and everything in it|and its contents|và nội dung bên trong|trở xuống");
// Whose the folder is changes nothing.
set!(OWNED, "của dự án|của dự án này|của repo|của project|của app|của công ty|của khách|của khách hàng|của tôi|của mình|of the project|of this project|of the repo|of this repo|of the app");
static FILE: LazyLock<Set> = LazyLock::new(|| Set::new(group("filewords")));

fn path_at(cx: &Cx, at: usize) -> Option<(Vec<String>, usize)> {
    let mut i = at;
    let (mut folder, mut file) = (false, false);
    let whole = |(l, mut end): (Vec<String>, usize)| {
        while let Some(e) = AFTER.at(cx, end).or_else(|| OWNED.at(cx, end)) {
            end = e;
        }
        Some((l, end))
    };
    if let Some(found) = named_files(cx, i, false) {
        return whole(found);
    }
    while let Some(e) = BEFORE.at(cx, i) {
        if let Some(found) = english_folder(cx, i) {
            return whole(found);
        }
        folder = FOLDER.at(cx, i).is_some();
        file = (i..e).any(|k| FILE.at(cx, k) == Some(e));
        i = e;
        if let Some(found) = named_files(cx, i, folder) {
            return whole(found);
        }
    }
    if !folder && !file && is_code(cx, i) {
        return None;
    }
    if let Some(found) = long_name(cx, i, folder, file) {
        return whole(found);
    }
    // "file Excel", "Python files".
    if let Some(Tok::Word(w)) = cx.toks.get(i) {
        let after = FILE.at(cx, i + 1);
        // "file Excel và Word"
        let goes_on = || i == at && at > 1 && joins(cx, at - 1) && cx.toks[at - 2].word().is_some_and(|b| kind_of(&b.low).is_some()) && matches!(w.low.as_str(), "excel" | "word" | "powerpoint" | "pdf" | "ảnh" | "video" | "csv");
        if let Some(l) = kind_of(&w.low).filter(|_| file || after.is_some() || goes_on()) {
            return Some((l, after.unwrap_or(i + 1)));
        }
    }
    let (p, mut end) = match cx.toks.get(i)? {
        Tok::Lit(t, _) if t.trim() == ".env" && several(cx, at, i) => (env_files(), i + 1),
        Tok::Word(w) if w.low == ".env" && several(cx, at, i) => (env_files(), i + 1),
        Tok::Lit(t, _) => {
            let t = t.trim();
            // "thư mục “KH, NCC”", "the “Hợp đồng” folder": a name as it stands.
            let folder = folder || FOLDER.at(cx, i + 1).is_some();
            if folder && !path_like(t) && t.chars().any(char::is_alphanumeric) && t.chars().count() < 120 {
                return whole((vec![t.trim_end_matches(['/', '\\']).to_string()], i + 1));
            }
            if t.contains(' ') && !t.contains(['/', '\\', '.']) && !folder {
                return None;
            }
            // `foo()` or `useState` are no files; `docs/api` in quotation
            // marks is one, whatever its folder is called.
            let written = is_pair(t) && !t.contains(' ') && t.chars().any(char::is_lowercase);
            if !path_like(t) && !written && !folder && !t.contains(['.', '-', '_']) || PRODUCTS.contains(&t.to_lowercase().as_str()) {
                return None;
            }
            // "báo cáo (1).pdf"
            if t.contains(['(', ',']) && t.rsplit_once('.').is_some_and(|(stem, e)| !stem.is_empty() && EXTS.contains(&e.to_lowercase().as_str())) && !t.contains(['{', '}', '=', ';', '<', '>', '|', '?']) {
                return whole((vec![t.to_string()], i + 1));
            }
            // (`.changeset`: written out it is that very name.)
            (patterns_of(t)?.into_iter().take(if t.starts_with('.') { 1 } else { 9 }).collect(), i + 1)
        }
        Tok::Word(w) => {
            let named_after = cx.toks.get(i + 1).and_then(Tok::word).is_some_and(|n| matches!(n.low.as_str(), "folder" | "directory" | "dir"));
            // "generated files" tells what kind they are, not where.
            let kind = matches!(w.low.as_str(), "generated" | "legacy") && !folder && !named_after;
            if path_like(&w.raw) && !kind {
                (patterns_of(&w.raw)?, i + 1)
            } else if (folder || named_after) && names_folder(cx, i, folder) {
                // "thư mục KeToan cũ" may be the name of another one.
                let words = name_run(cx, i, 6);
                let tail = folder && said_vietnamese(cx, i) && words.len() > 1;
                (if tail { vec![names::folder(&words, 1)] } else { patterns_of(&w.raw)? }, i + 1)
            } else if usual_folder(cx, i) {
                (patterns_of(&format!("{}/", w.raw))?, i + 1)
            } else {
                return None;
            }
        }
        Tok::Sep(_) => return None,
    };
    while let Some(e) = AFTER.at(cx, end).or_else(|| OWNED.at(cx, end)) {
        end = e;
    }
    Some((p, end))
}

/// `console.log`, `.unwrap`, `process.env`: pieces of code that end as files do.
/// "Không thêm console.log" speaks of what stands in the code; only "file" beside
/// the name makes it one of a file.
fn is_code(cx: &Cx, i: usize) -> bool {
    const MORE: &[&str] = &["process.env", "import.meta.env", "logger.log", "math.log"];
    let name = match cx.toks.get(i) {
        Some(Tok::Word(w)) => w.low.clone(),
        Some(Tok::Lit(t, _)) => one_spelling(t.trim()),
        _ => return false,
    };
    path_like(&name) && FILE.at(cx, i + 1).is_none() && (MORE.contains(&name.as_str()) || BANS.iter().any(|b| b.names.contains(&name.as_str())))
}

/// "hoặc" in the one spelling all words here have ([`text::one_spelling`]).
const HOAC: &str = "h\u{1ecd}\u{103}c";

/// What stands between two entries of a list.
fn joins(cx: &Cx, at: usize) -> bool {
    matches!(cx.sep(at), Some(',' | '/')) || cx.toks.get(at).and_then(Tok::word).is_some_and(|w| matches!(w.low.as_str(), "và" | "va" | HOAC | "hoac" | "hay" | "and" | "or"))
}

/// Whether one of these words stands right in front of `at`, but for words that say
/// nothing.
fn stands_behind(cx: &Cx, at: usize, words: &Set) -> bool {
    let mut to = at;
    while let Some(n) = (1..=to.min(3)).find(|n| FILLER.at(cx, to - n) == Some(to)) {
        to -= n;
    }
    (1..=to.min(3)).any(|n| words.at(cx, to - n) == Some(to))
}

/// "trong src và docs", "node_modules, dist, build": folders most projects
/// have, behind a word for a place.
fn usual_folder(cx: &Cx, i: usize) -> bool {
    set!(PLACE, "trong|bên trong|ngoài|bên ngoài|in|inside|within|under|outside|outside of");
    // ("trong app", "trong server", "trong build": this app, a machine, a step.)
    const SURE: &[&str] = &["src", "docs", "node_modules", "dist", "backend", "frontend", "components", "utils", "helpers", "assets", "packages", "lib", "libs", "crates", "vendor", "migrations", "venv", ".venv", "__pycache__", ".next", ".git", ".github", ".vscode"];
    let sure = |i: usize| cx.toks.get(i).and_then(Tok::word).is_some_and(|w| SURE.contains(&w.low.as_str()));
    let is = |i: usize| sure(i) || cx.toks.get(i).and_then(Tok::word).is_some_and(|w| [ROOTS, FOLDERS, crate::coding::command_risk::BUILD_DIRS].iter().any(|l| l.contains(&w.low.as_str())));
    // "Do not update packages.", "Không cập nhật libs.": libraries, and new versions of
    // them. (Who edits or touches `packages` means the folder.)
    set!(RENEW, "update|updating|upgrade|upgrading|change|changing|cập nhật|nâng cấp|thay đổi");
    let library = |k: usize| cx.toks.get(k).and_then(Tok::word).is_some_and(|w| matches!(w.low.as_str(), "packages" | "libs" | "crates"));
    if library(i) {
        let first = std::iter::successors(Some(i), |k| (*k >= 2 && joins(cx, k - 1) && library(k - 2)).then(|| k - 2)).last().unwrap_or(i);
        if stands_behind(cx, first, &RENEW) {
            return false;
        }
    }
    if is(i) && in_a_row(cx, i, &is, &sure) {
        return true;
    }
    let mut first = i;
    while first >= 2 && joins(cx, first - 1) && is(first - 2) {
        first -= 2;
    }
    // "Không đụng vào src.": names that are nothing else, and end the clause.
    const PLAIN: &[&str] = &["src", "docs", "tests", "node_modules", "backend", "frontend", "components", "utils", "assets", "packages", "libs", "crates"];
    let edited = first > 0 && (1..=first.min(3)).any(|n| verb_kind(cx, first - n) & DO_EDIT != 0 && KINDS.iter().any(|k| k.at(cx, first - n) == Some(first)));
    let plain = cx.toks[i].word().is_some_and(|w| PLAIN.contains(&w.low.as_str())) && edited && (i + 1 >= cx.toks.len() || cx.sep(i + 1).is_some() || joins(cx, i + 1) || FILLER.at(cx, i + 1).is_some() || REASON.at(cx, i + 1).is_some());
    // ... in a row with a sure one ("trong node_modules, dist, build") they are.
    let row = std::iter::successors(Some(first), |k| (joins(cx, k + 1) && is(k + 2)).then_some(k + 2)).any(sure);
    // "Không sửa file trong config." ("trong server": a machine, more likely.)
    let machine = cx.toks[i].word().is_some_and(|w| matches!(w.low.as_str(), "server" | "client" | "build"));
    set!(OF_FILES, "file|files|tệp|tệp tin|code|mã nguồn|source code|source files");
    let of_files = (1..=first.min(3)).any(|n| PLACE.at(cx, first - n) == Some(first) && (1..=(first - n).min(2)).any(|m| OF_FILES.at(cx, first - n - m) == Some(first - n)));
    is(i) && (of_files && !machine || row && (1..=first.min(3)).any(|n| PLACE.at(cx, first - n) == Some(first)) || plain)
}

/// "Không commit node_modules, dist, build.", "Không xoá thư mục dist và build.": what
/// stands in a row of folders behind such a verb is one, though the word may mean
/// something to do elsewhere. (Where something to do follows, "…, build hay chạy
/// test", nobody can tell.)
fn in_a_row(cx: &Cx, i: usize, is: &dyn Fn(usize) -> bool, sure: &dyn Fn(usize) -> bool) -> bool {
    set!(INTO_GIT, "commit|committing|check in|checking in|git add|stage|staging");
    set!(PUTS, "push|pushing|đẩy|đưa|để|put|add|changes to|changes in|edits to|thay đổi trong|thay đổi của|thay đổi vào|thay đổi ở");
    set!(PLACE, "trong|bên trong|ngoài|bên ngoài|in|inside|within|under|outside|outside of");
    set!(TO_GIT, "lên git|vào git|lên repo|vào repo|lên github|vào commit|to git|into git|in git|to the repo|into the repo|to the repository|into the repository|to github|into version control");
    let path = |k: usize| match cx.toks.get(k) {
        Some(Tok::Word(w)) => path_like(&w.raw),
        Some(Tok::Lit(t, _)) => path_like(t),
        _ => false,
    };
    let entry = |k: usize| is(k) || path(k);
    // ("a, b, or c": two signs stand between them.)
    let before = |k: usize| (1..=2).find(|n| k > *n && (k - n..k).all(|j| joins(cx, j)) && entry(k - n - 1)).map(|n| k - n - 1);
    let behind = |k: usize| (1..=2).find(|n| (k + 1..=k + n).all(|j| joins(cx, j)) && entry(k + n + 1)).map(|n| k + n + 1);
    let from = std::iter::successors(Some(i), |k| before(*k)).last().unwrap_or(i);
    let row: Vec<usize> = std::iter::successors(Some(from), |k| behind(*k)).collect();
    let mut next = row.last().map_or(i, |k| k + 1);
    let ends = if joins(cx, next) {
        while joins(cx, next) {
            next += 1;
        }
        verb_kind(cx, next) == 0
    } else {
        next >= cx.toks.len() || cx.sep(next).is_some() || [&*AFTER, &*FILLER, &*REASON, &*CONDITION, &*TO_GIT].iter().any(|s| s.at(cx, next).is_some())
    };
    let (mut to, mut called) = (from, false);
    while let Some(n) = (1..=to.min(3)).find(|n| FOLDER.at(cx, to - n) == Some(to) || FILLER.at(cx, to - n) == Some(to)) {
        called |= FOLDER.at(cx, to - n) == Some(to);
        to -= n;
    }
    let verb = |s: &Set| (1..=to.min(3)).any(|n| s.at(cx, to - n) == Some(to));
    let known = row.iter().any(|k| sure(*k) || path(*k));
    let build = |k: &usize| cx.toks[*k].word().is_some_and(|w| crate::coding::command_risk::BUILD_DIRS.contains(&w.low.as_str()));
    ends && (known && row.len() > 1 && (called || verb(&PUTS) || verb(&PLACE) || verb(&KINDS[2]) || verb(&KINDS[3]) || verb(&KINDS[5])) || verb(&INTO_GIT) && (row.len() > 1 || row.iter().all(build)))
}

/// "các file .env", ".env files": every one of them, not the one of that name.
fn several(cx: &Cx, from: usize, at: usize) -> bool {
    set!(MANY, "các|những|mấy|mọi|tất cả|tất cả các|bất kỳ|any|all|every");
    cx.toks.get(at + 1).and_then(Tok::word).is_some_and(|w| w.low == "files") || (from.saturating_sub(1)..at).any(|i| MANY.at(cx, i).is_some_and(|e| e <= at))
}

/// Where keys are. `.env.example` and its like are there to be read.
fn env_files() -> Vec<String> {
    [".env", ".env.local", ".env.*.local", ".env.development", ".env.dev", ".env.production", ".env.prod", ".env.staging", ".env.test"].iter().map(|s| s.to_string()).collect()
}

/// The words that stand together from `at` on, at most `most`: as far as a name
/// may reach.
fn run<'t>(cx: &Cx<'t>, at: usize, most: usize) -> Vec<&'t str> {
    set!(CLOSES, "nếu|khi|trừ|ngoại trừ|vì|thì|để|hoặc|if|when|unless|except|because");
    let toks = cx.toks;
    let more = |i: &usize| *i == at || CLOSES.at(cx, *i).is_none();
    (at..toks.len().min(at + most)).take_while(more).map_while(|i| toks[i].word().map(|w| w.raw.as_str())).collect()
}

/// What of a folder's name may stand behind a dash or in brackets, as words for
/// [`names::folder`], and where that ends. (Which brackets they were the words
/// do not tell, nor whether it was "&" or "+": `?` is either.)
fn behind_a_sign(cx: &Cx, mut at: usize) -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::new();
    while out.len() < 8 {
        let words: Vec<String> = match cx.sep(at) {
            Some(c @ ('-' | '—' | '/')) if at > 0 => {
                let next = run(cx, at + 1, 6);
                if next.is_empty() {
                    return (out, at);
                }
                at += 1 + next.len();
                let sign = match c { '-' => "-", '—' => "—", _ => "?" };
                std::iter::once(sign.to_string()).chain(next.iter().map(|w| w.to_string())).collect()
            }
            Some('(') => {
                let next = run(cx, at + 1, 6);
                // ("(src/KeToan)" says where it is.)
                let path = next.iter().any(|w| w.contains(['/', '\\']) || path_like(w));
                if path || next.is_empty() || cx.sep(at + 1 + next.len()) != Some(')') {
                    return (out, at);
                }
                at += 2 + next.len();
                vec![format!("?{}?", next.join(" "))]
            }
            _ => return (out, at),
        };
        out.extend(words);
    }
    (out, at)
}

/// The word in front of `at` is "mục" (or "muc"), or the sentence is written
/// with accents: then what is called a folder is said in Vietnamese.
fn said_vietnamese(cx: &Cx, at: usize) -> bool {
    cx.marked || at > 0 && cx.toks[at - 1].word().is_some_and(|w| w.bare == "muc")
}

/// Whether a plain word beside "thư mục" or "folder" is its name. In "This
/// folder is read-only", "the whole folder" and "thư mục nào" none is named,
/// and a rule that protects the folder `is` protects nothing. `behind`: it
/// stands behind that word.
fn names_folder(cx: &Cx, i: usize, behind: bool) -> bool {
    // Folders of projects and people, beside [`ROOTS`] and [`FOLDERS`].
    const USUAL: &[&str] = &[
        "reports", "report", "images", "img", "uploads", "upload", "downloads", "logs", "log", "tmp", "backup", "backups", "archive", "archives", "invoices", "contracts", "customers", "orders", "photos", "videos", "documents", "fixtures", "mocks", "locales", "i18n", "database", "schemas", "seeds",
        "hooks", "store", "stores", "layouts", "partials", "themes", "icons", "media", "posts", "blog", "notebooks", "datasets", "models", "checkpoints", "deploy", "deployment", "k8s", "charts", "terraform", "e2e", "cypress", "coverage", "target", "out", "obj", "venv", "secrets", "certs", "drafts",
        "payments", "billing", "auth", "admin", "users", "samples", "demo", "demos", "sql", "nginx", "docker", "ansible", "proto", "protos", "schema", "locale", "lang", "content", "staging", "production", "marketing", "accounting", "testing", "reporting", "onboarding", "training", "pricing",
    ];
    // What is said about a folder: in English in front of the word or behind
    // it, in Vietnamese behind it.
    set!(
        SAID,
        "that|this|these|those|it|its|which|what|whichever|any|each|every|either|neither|no|some|all|both|other|another|same|such|whole|entire|complete|full|empty|new|newest|old|oldest|older|latest|last|first|second|third|next|previous|current|present|original|existing|own|parent|child|root|main|top|outer|inner|upper|lower|left|right|given|specified|specific|certain|particular|relevant|corresponding|respective|appropriate|correct|wrong|proper|exact|actual|real|physical|virtual|default|usual|normal|regular|standard|private|local|remote|global|temporary|temp|permanent|hidden|visible|protected|important|critical|sensitive|secret|confidential|personal|official|final|single|separate|different|similar|related|unrelated|mentioned|named|unnamed|nested|destination|source|output|input|install|installation|project|project's|repo|repo's|repository|codebase|workspace|working|work|home|user|user's|my|your|our|their|his|her|system|program|application|company|team|department|following|above|below|said|chosen|selected|open|opened|closed|locked|and|or|with|without|you|if|when|unless|except|outside|inside|within|of|for|from|to|in|on|at|by|as|is|are|was|were|be|must|should|may|might|can|cannot|could|will|would|shall|has|have|had|does|do|not|never|always|only|also|too|please|anymore|again|ever|now|here|there|directly|manually|yourself|itself|structure|tree|layout|hierarchy|name|names|path|paths|contents|permissions|level|unasked|either|contains|holds|before|after|while|until|because|since|so|but|than|then"
    );
    set!(
        NOI,
        "goc|cu|moi|nay|do|kia|ay|nao|gi|nha|nhe|nhen|nghe|hen|a|dau|sao|khi|cho|sau|truoc|trong|ngoai|tren|duoi|hay|hoac|va|con|cha|chung|rieng|ngay|ra|vao|len|xuong|theo|qua|xong|thay|bang|tu|den|voi|cua|toi|minh|ban|em|anh|chi|la|co|bi|duoc|da|dang|se|khong|chua|can|phai|muon|neu|thi|ma|vi|tru|het|ca|luon|nua|giup|them|lai|project|root|workspace|home|working|repo|tạm|this|that|and|or|if|please"
    );
    let Some(w) = cx.toks.get(i).and_then(Tok::word) else { return false };
    let (raw, low) = (w.raw.as_str(), w.low.as_str());
    if !raw.is_ascii() || !raw.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')) {
        return false;
    }
    if ROOTS.contains(&low) || FOLDERS.contains(&low) || USUAL.contains(&low) {
        return true;
    }
    let vietnamese = behind && said_vietnamese(cx, i);
    if (if vietnamese { &NOI } else { &SAID }).at(cx, i).is_some() {
        return false;
    }
    let part = ["-only", "-level", "-wide", "-owned", "-generated", "-specific", "-related", "-made"].iter().any(|e| low.ends_with(e)) || ["non-", "sub-", "auto-", "so-"].iter().any(|b| low.starts_with(b));
    if raw.contains(|c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '/')) || raw.contains('-') && !part {
        return true;
    }
    if !behind {
        // "the shared folder", "the working folder": what kind of one.
        return !part && !["ing", "ed", "able", "ible", "ful", "less", "ly", "ive"].iter().any(|e| low.ends_with(e));
    }
    // In English nothing that stands behind "folder" is plain and its name.
    // Typed without accents ("thu muc hop dong"), only a last word can be one.
    let last = !matches!(cx.toks.get(i + 1), Some(Tok::Word(_) | Tok::Lit(..)));
    vietnamese && (cx.marked || last)
}

/// The words a name may consist of: where a ban or an order begins the sentence
/// goes on ("Thư mục KeToan chỉ được đọc").
fn name_run<'a>(cx: &'a Cx, at: usize, most: usize) -> Vec<&'a str> {
    let mut words = run(cx, at, most);
    let begins = |k: usize| [&*NEG, &*ONLY, &*POS].iter().any(|s| s.at(cx, k).is_some());
    words.truncate((1..words.len()).find(|k| begins(at + k)).unwrap_or(words.len()));
    words
}

/// The name of a document in words, right behind the verb or behind "file":
/// "danh sách KH.xlsx", "Báo cáo tháng 12 - bản cuối.docx", "báo cáo (1).pdf".
/// What ends as documents do is a name, whatever its words mean elsewhere.
fn document_name(cx: &Cx, at: usize, file: bool) -> Option<(Vec<String>, usize)> {
    const DOCUMENTS: &[&str] = &[
        "xlsx", "xls", "xlsm", "csv", "ods", "docx", "doc", "odt", "rtf", "pptx", "ppt", "pdf", "txt", "zip", "rar", "7z", "jpg", "jpeg", "png", "gif", "psd", "ai", "cdr", "mp3", "mp4", "mov", "avi", "wav", "mpp", "vsdx",
    ];
    // Words that join two things or say where one is, and those for a part of
    // a document: "dòng đầu của bảng giá.csv" is not the file.
    set!(PART_OF, "cột|dòng|hàng|ô|sheet|trang|slide|tiêu đề|mục|phần|đoạn|chữ|giá trị|định dạng|font|màu|cell|cells|row|rows|column|columns|line|lines|page|pages|header|footer");
    set!(JOINS, "trong|ở|vào|ngoài|và|hoặc|hay|and|or|in|inside|to|into|from|như|such as|like|trừ|except");
    let ends = |w: &str| w.rsplit_once('.').is_some_and(|(stem, e)| !stem.is_empty() && DOCUMENTS.contains(&e.to_lowercase().as_str())) && !w.contains(['/', '\\', '*']);
    let mut parts: Vec<String> = Vec::new();
    let (mut i, mut bracket) = (at, false);
    loop {
        match cx.toks.get(i)? {
            Tok::Word(w) => {
                if JOINS.at(cx, i).is_some() || !file && (NEG.at(cx, i).is_some() || CONDITION.at(cx, i).is_some() || i == at && PART_OF.at(cx, i).is_some()) {
                    return None;
                }
                // "file Excel (gia.xlsx, luong.xlsx)": those are the names.
                if bracket && ends(&w.raw) && !w.raw.contains(')') {
                    return None;
                }
                parts.push(format!("{}{}", if std::mem::take(&mut bracket) { "(" } else { "" }, w.raw));
                i += 1;
                if ends(&w.raw) {
                    break;
                }
            }
            Tok::Sep('-') if !parts.is_empty() => {
                parts.push("-".into());
                i += 1;
            }
            Tok::Sep('(') if !parts.is_empty() && !bracket => {
                bracket = true;
                i += 1;
            }
            Tok::Sep(')') if parts.iter().any(|p| p.starts_with('(')) => {
                parts.last_mut()?.push(')');
                i += 1;
            }
            _ => return None,
        }
        if parts.len() > 12 {
            return None;
        }
    }
    let words: Vec<&str> = parts.iter().map(String::as_str).collect();
    // ("Không xoá a.txt": a name of one word is read as any path.)
    let signs = words.iter().any(|w| *w == "-" || w.starts_with('('));
    (words.len() > 1 && words[0] != "-").then(|| {
        let capital = words.iter().position(|w| w.chars().next().is_some_and(char::is_uppercase));
        (vec![if signs { words.join(" ") } else { names::file(&words, capital.filter(|c| c + 1 < words.len()).unwrap_or(0)) }], i)
    })
}

/// A name of several words, as people give files: "ghi chú.txt", "Sổ quỹ tháng
/// 12.csv", "Báo giá/**", behind "thư mục" one that begins with a capital
/// ("thư mục Hợp đồng"), and a path with spaces (`D:\Kế toán\Sổ quỹ`). Where it
/// ends or begins is open ([`names`]).
/// `file`: the word for one stands in front of it.
fn long_name(cx: &Cx, at: usize, folder: bool, file: bool) -> Option<(Vec<String>, usize)> {
    set!(
        NONE,
        "chỉ|cấm|nghiêm cấm|đừng|chớ|xin|vẫn|cũng|đều|giữ|như|là|có|đuôi|loại|dạng|kiểu|của|cho|với|và|hoặc|hay|trong|ở|vào|ngoài|trừ|tên|này|đó|nào|dòng|cột|trang|sheet|lỗi|nội dung|số liệu|dữ liệu|khi|nếu|mà|từ|theo|bằng|sang|thành|trên|dưới|đang|đã|sẽ|được|bị|chưa|không|phải|cần|muốn|lại|thêm|gì|nữa|luôn|giúp|vì|thì|nhưng|bất kỳ|mọi|các|những|hãy|khác|outside|beyond|instead|để|nhé|nha|nhe|nhá|nghe|nghen|hen|ạ|à|đâu|đấy|đây|kia|kìa|ấy|hết|bao giờ|dù|dẫu|dù cho|cho dù|mặc dù|kể cả|tuyệt đối|trước|sau|do|tại|rồi|đi|giùm|hộ|such as|like|named|called|of|for|with|without|and|or|in|inside|to|from|by|that|which|as|when|if|unless|except|line|lines|column|row|all|any|the|a|an|is|are|was|were|must|should|may|can|cannot|will|has|have|please|anymore|again|ever|now|directly|yourself|at|on|before|after|even|because|since|so|but|not|never|always|only|too|either"
    );
    // "thư mục Khách hàng của công ty": whose it is.
    set!(WHOSE, "của|of");
    // "thư mục 1. Hợp đồng"
    let number = cx.toks.get(at).and_then(Tok::word).filter(|w| folder && w.raw.len() <= 3 && w.raw.bytes().all(|b| b.is_ascii_digit()) && matches!(cx.sep(at + 1), Some('.' | ')')));
    if let Some(number) = number.filter(|_| cx.toks.get(at + 2).and_then(Tok::word).is_some_and(|w| w.raw.chars().next().is_some_and(char::is_uppercase))) {
        let (names, end) = long_name(cx, at + 2, true, false).or_else(|| Some((vec![cx.toks[at + 2].word()?.raw.clone()], at + 3)))?;
        let mark = cx.sep(at + 1).unwrap_or('.');
        return Some((names.into_iter().map(|p| format!("{}{mark} {p}", number.raw)).collect(), end));
    }
    if let Some(found) = (!folder).then(|| document_name(cx, at, file)).flatten() {
        return Some(found);
    }
    let words = name_run(cx, at, 8);
    // ("thư mục Dữ liệu gốc": with a capital it is a name after all.)
    set!(KINDS_OF_THINGS, "dữ liệu|số liệu|nội dung|dòng|cột|trang|lỗi|line|lines|column|row");
    let named = |k: usize| k == 0 && folder && words[0].chars().next().is_some_and(char::is_uppercase) && KINDS_OF_THINGS.at(cx, at).is_some();
    // ("Cty A & B": a capital letter by itself is no article.)
    let letter = |k: usize| k > 0 && words[k].len() == 1 && words[k].as_bytes()[0].is_ascii_uppercase();
    // (Where another path begins from a drive on, this one has ended. In "ghi file ra C:\"
    // there is only one.)
    let next = |k: usize| k > 0 && words[0].contains(['/', '\\']) && at_a_drive(words[k]);
    let n = (0..words.len()).find(|k| NONE.at(cx, at + k).is_some() && !named(*k) && !letter(*k) || next(*k)).unwrap_or(words.len());
    if n == 0 {
        return None;
    }
    // From a drive or a folder on, nothing can stand in front of it.
    let rooted = |w: &str| w.contains(['/', '\\']) && !w.contains("://");
    let whole = |w: &str| {
        let last = w.rsplit(['/', '\\']).next().unwrap_or("");
        w.ends_with(['/', '\\']) || w.ends_with("/*") || w.ends_with("/**") || last.rsplit_once('.').is_some_and(|(stem, e)| !stem.is_empty() && EXTS.contains(&e.to_lowercase().as_str()))
    };
    if let Some(k) = (0..n).find(|k| whole(words[*k])) {
        // (A word that is a path of its own already is one thing, this another.)
        if k == 0 || !rooted(words[0]) && words[..k].iter().any(|w| path_like(w) && !rooted(w)) {
            return None;
        }
        if rooted(words[0]) {
            return Some((vec![words[..=k].join(" ")], at + k + 1));
        }
        // "file cấu hình config.json" names config.json, "bảng Báo giá.xlsx"
        // most likely Báo giá.xlsx. ("…, thỉnh thoảng sửa docs/": words of the
        // sentence in front of a name that needs none.)
        let stem = words[k].trim_start_matches('.').split('.').next().unwrap_or("");
        let plain = stem.is_ascii() && !stem.chars().all(|c| c.is_ascii_digit());
        if !file && (plain || verb_kind(cx, at) != 0) {
            return None;
        }
        let capital = (0..=k).find(|i| words[*i].chars().next().is_some_and(char::is_uppercase));
        let from = capital.unwrap_or(if plain { k } else { 0 });
        return Some((vec![names::file(&words[..=k], from)], at + k + 1));
    }
    if rooted(words[0]) && !is_pair(words[0]) {
        let sure = (0..n).rev().find(|k| rooted(words[*k])).unwrap_or(0);
        return path_in_words(cx, at, &words, n, sure);
    }
    // "Hợp đồng", "2026 Hợp đồng"
    let upper = |w: &str| w.chars().next().is_some_and(char::is_uppercase);
    let capital = upper(words[0]) || words[0].starts_with(|c: char| c.is_ascii_digit()) && words[1..n].iter().any(|w| upper(w));
    // "Hợp đồng - 2026", "Dự án [2026]": the name may go on behind the sign.
    let (more, behind) = behind_a_sign(cx, at + words.len());
    if !folder || !capital || n > 6 || words[..n].iter().any(|w| path_like(w)) || n == 1 && words[0].is_ascii() && more.is_empty() {
        return None;
    }
    let end = match WHOSE.at(cx, at + n) {
        Some(_) if n < words.len() => (n + 1..words.len()).find(|k| NONE.at(cx, at + k).is_some()).unwrap_or(words.len()),
        _ => n,
    };
    let all: Vec<&str> = words.iter().copied().chain(more.iter().map(String::as_str)).collect();
    // "Hợp đồng - 2026.", "Hợp đồng (cũ).", "Mua & bán." with nothing behind it
    // and no word in it that says something: most likely all of that.
    let from = at + words.len();
    // ("Hợp đồng (đã ký)": in brackets fewer words say something.)
    set!(EXPLAINS, "trong|ngoài|trừ|ở|nếu|khi|vì|để|là|như|ví dụ|vd|tức|gồm|xem|quan trọng|in|inside|under|except|if|when|because|for|see|important");
    let boxed = cx.sep(from) == Some('(');
    let says = |k: usize| if boxed { &*EXPLAINS } else { &*NONE }.at(cx, k).is_some() || CONDITION.at(cx, k).is_some() || NEG.at(cx, k).is_some() || ONLY.at(cx, k).is_some() || verb_kind(cx, k) != 0;
    let whole = n == words.len() && !more.is_empty() && more.len() <= 4 && !matches!(cx.toks.get(behind), Some(Tok::Word(_) | Tok::Lit(..))) && !(from..behind).any(says);
    if !whole {
        return Some((vec![if all.len() > 1 { names::folder(&all, n) } else { words[0].to_string() }], at + end));
    }
    let mut out = vec![names::folder(&all, all.len())];
    // "thư mục Báo giá & Hợp đồng": they may be two.
    let second = run(cx, from + 1, 6);
    if cx.sep(from) == Some('/') && second.first().is_some_and(|w| upper(w)) {
        out.push(second.join(" "));
    }
    Some((out, behind))
}

/// `D:\web`, `\\server\share`, `~/web`, `%USERPROFILE%\web`: nothing stands in front of it.
fn at_a_drive(w: &str) -> bool {
    let letter = w.chars().nth(1) == Some(':') && w.starts_with(|c: char| c.is_ascii_alphabetic());
    w.contains(['/', '\\']) && (letter || w.starts_with(['~', '%']) || w.starts_with("\\\\"))
}

/// A path in words, of which `n` may belong to it: `D:\Kế toán 2026\Hợp đồng`,
/// `D:\Client Files`. Up to its last stroke, in the word `sure`, it is certain; how many
/// of the words behind that are a part of the name the disk says ([`names`]).
fn path_in_words(cx: &Cx, at: usize, words: &[&str], n: usize, sure: usize) -> Option<(Vec<String>, usize)> {
    // When and how something is done: words of the sentence.
    set!(NO_NAME, "lúc|buổi|ban|hôm|ngày|đêm|tối|trưa|chiều|giờ|mỗi|during|today|tonight|tomorrow|till|manually|by hand|thủ công|bằng tay|trực tiếp|rất|quan trọng|xem|gồm|tức|very|important|see");
    // Which of the files are meant: "newer than 7 days", "other than drafts".
    set!(
        WHICH,
        "than|other|newer|older|larger|bigger|smaller|longer|last|past|next|made|created|modified|changed|updated|saved|added|written|uploaded|downloaded|used|needed|shared|dated|marked|named|starting|ending|containing|matching|belonging|excluding|including|besides|apart|under|over|above|below|between|around|about|via|using|once|where|who|whose|it|they|them|their|our|his|her|still|yet|more|less|some|each|every|both|into|onto|within|tagged|days|weeks|months|years|hơn|quá|trở lên|gần đây|gần nhất|mới nhất|cũ nhất|lớn nhất|vừa tạo|vừa tải|tuần này|tuần trước|tuần qua|tháng này|tháng trước|tháng qua|năm nay|năm ngoái|năm trước|năm cũ|còn lại"
    );
    // "D:\Backup năm 2025", "… quý 3": the files of that time, and the folder may be another.
    // (Without accents "so quy" may be "sổ quỹ": there a number has to follow.)
    set!(PERIOD, "năm|tháng|quý|tuần");
    let period = |k: usize| PERIOD.at(cx, k).is_some_and(|e| cx.marked || cx.toks.get(e).and_then(Tok::word).is_some_and(|w| w.raw.starts_with(|c: char| c.is_ascii_digit())));
    let first = words[0];
    let drive = at_a_drive(first);
    let big = |k: usize| words[k].starts_with(|c: char| c.is_uppercase() || c.is_ascii_digit());
    let says = |k: usize| [&*NO_NAME, &*FILLER, &*REASON, &*CONDITION, &*NEG, &*ONLY, &*POS, &*ASKV].iter().any(|s| s.at(cx, k).is_some()) || verb_kind(cx, k) != 0;
    // In plain letters a word may as well be one of the sentence. From a drive on it is
    // taken for a part of the name unless it says something ("D:\Hop dong"); in the
    // project only one with a capital is ("src/gen files" are files there).
    let own = |k: usize| drive && !says(at + k) && !period(at + k) && WHICH.at(cx, at + k).is_none();
    let n = if words[..=sure].iter().all(|w| w.is_ascii()) { (sure + 1..n).find(|k| !big(*k) && !own(*k)).unwrap_or(n) } else { n };
    // "D:\web folder": the word for it, most likely.
    let likely = (sure + 1..n).find(|k| !big(*k) && AFTER.at(cx, at + k).is_some()).unwrap_or(n);
    // "D:\Hợp đồng - 2026", "C:\Users\PC\OneDrive - Công ty\Sổ quỹ"
    let from = at + words.len();
    let (mut more, mut behind) = if drive && n == words.len() && !says(from + 1) { behind_a_sign(cx, from) } else { (Vec::new(), from) };
    // ("… - Công ty\Sổ quỹ nhé": the last word is said to PUNI.)
    let polite = |k: &usize| (*k..cx.toks.len()).all(|j| cx.toks[j].word().is_none() || FILLER.at(cx, j).is_some());
    if let Some(end) = (from + 1..behind).find(polite).filter(|_| more.len() == behind - from) {
        more.truncate(end - from);
        behind = end;
    }
    if n == 1 && more.is_empty() && !first.contains(' ') {
        // One word: read as any path.
        return None;
    }
    let front = words[..=sure].join(" ");
    let all: Vec<&str> = std::iter::once(front.as_str()).chain(words[sure + 1..].iter().copied()).chain(more.iter().map(String::as_str)).collect();
    // "(ngoài thư mục Nhap)", "(bản nháp vẫn được)": what lets something out is no name, and
    // is weighed behind the path. ("D:\Mua & bán" and "D:\KeToan (cũ)" are names.)
    let lets_out = || {
        let (aside, inside) = (Cx::with(&cx.toks[from..behind], cx.marked), Cx::with(&cx.toks[from + 1..behind], cx.marked));
        let name = cx.sep(from) == Some('/') || EXAMPLE_ALONE.at(&inside, 0).is_some_and(|e| from + e + 2 >= behind);
        let free = except::Exception::read(&inside).is_some();
        free || !name && !harmless(&aside, 0)
    };
    let whole = !more.is_empty() && (polite(&behind) || !matches!(cx.toks.get(behind), Some(Tok::Word(_) | Tok::Lit(..)))) && !(from..behind).any(says) && !lets_out();
    let (likely, end) = if whole { (all.len(), behind) } else { (likely - sure, at + n) };
    Some((vec![if all.len() > 1 { names::folder(&all, likely) } else { front.clone() }], end))
}

fn paths_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    text_list(cx, at, path_at)
}

set!(WHERE_TO, "vào|sang|qua|đến|tới|ra|to|into");
// "… dù khách yêu cầu", "… even if I ask": all the more.
set!(EVEN, "dù|dẫu|dù cho|cho dù|mặc dù|kể cả|ngay cả|even if|even when|even though|no matter|regardless of|whatever");

// To give a file another place.
set!(AWAY, "chuyển|di chuyển|dời|move|moving|relocate");

/// Whether a sentence speaks of nothing but of moving something somewhere: "Không chuyển
/// file Excel vào thư mục KeToan." (Not "unless I tell you to", nor a reason: "because
/// customers link to them".)
fn heads_for(cx: &Cx) -> bool {
    let aside = |i: usize| [&*CONDITION, &*REASON, &*EVEN].iter().any(|s| s.at(cx, i).is_some());
    let n = cx.toks.len();
    let Some(from) = (0..n).find(|i| !any_verbs_at(cx, *i).is_empty()).and_then(|i| AWAY.at(cx, i)) else { return false };
    let there = (from..n).take_while(|i| cx.sep(*i).is_none() && !aside(*i)).any(|i| WHERE_TO.at(cx, i).is_some_and(|e| matches!(cx.toks.get(e), Some(Tok::Word(_) | Tok::Lit(..)))));
    there && !(0..n).any(|i| join(cx, i).is_some_and(|k| !aside(k)))
}

/// "tạo, sửa hay chuyển file", "delete or move anything": what is done to files on their
/// way into a folder, or out of it, which one of `verbs` has to say. The others as one
/// letter each ([`any_verbs_at`]); `bare` when no word says of what.
fn carries_at(cx: &Cx, at: usize, verbs: &Set) -> Vec<(Cap, usize)> {
    static THINGS: LazyLock<Vec<El>> = LazyLock::new(|| form("{files}? {anyq}?"));
    let (mut out, mut said): (Vec<(Cap, usize)>, Vec<String>) = (Vec::new(), Vec::new());
    let (mut i, mut carries, mut comma) = (at, false, false);
    loop {
        let end = match (verbs.at(cx, i), any_verbs_at(cx, i).pop()) {
            (Some(e), _) => {
                carries = true;
                e
            }
            (None, Some((Cap::Texts(l), e))) => {
                said.extend(l);
                e
            }
            _ => break,
        };
        // ("Không xoá, chuyển file vào thư mục Rác.": behind a comma alone it may be what
        // to do instead.)
        let ends = if carries && !comma { ways(&THINGS, cx, end) } else { Vec::new() };
        for (e, _) in ends {
            let mut l = said.clone();
            l.extend((e == end).then(|| "bare".to_string()));
            out.push((Cap::Texts(l), e));
        }
        let Some(n) = join(cx, end) else { break };
        comma = (end..n).all(|k| cx.sep(k) == Some(','));
        i = n;
    }
    out
}

fn brings_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static BRING: LazyLock<Set> = LazyLock::new(|| Set::new(group("bring")));
    carries_at(cx, at, &BRING)
}

fn takes_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static TAKE: LazyLock<Set> = LazyLock::new(|| Set::new(group("take")));
    carries_at(cx, at, &TAKE)
}

/// "edited or deleted": what is done to files, as [`verbs_at`] gives it.
fn participles_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(EDITED, "edited|changed|modified|touched|altered|updated|overwritten|moved|renamed|written to");
    set!(DELETED, "deleted|removed");
    set!(SEEN, "read|opened|printed|viewed|shown|accessed");
    text_list(cx, at, |cx, at| [(&*EDITED, "e"), (&*DELETED, "d"), (&*SEEN, "r")].iter().find_map(|(s, k)| s.at(cx, at).map(|e| (vec![k.to_string()], e))))
}

/// "sửa, xoá hay di chuyển": what is done to files, as one letter each (the
/// last of those that fit alike).
fn verbs_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    // ("Không thêm file" by itself has forms of its own.)
    let alone = |c: &Cap| matches!(c, Cap::Texts(l) if l.iter().all(|k| matches!(k.as_str(), "c" | "w" | "k")));
    any_verbs_at(cx, at).into_iter().filter(|(c, _)| !alone(c)).collect()
}

/// ... those too that only make or fill files.
fn any_verbs_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static EDIT: LazyLock<Set> = LazyLock::new(|| Set::new(group("edit")));
    static DEL: LazyLock<Set> = LazyLock::new(|| Set::new(group("del")));
    static READ: LazyLock<Set> = LazyLock::new(|| Set::new(group("read")));
    // To rename a file is not to change what stands in it, and to open one may
    // be to show it in its program, or to run it.
    set!(MOVE, "đổi tên|đặt lại tên|di chuyển|dời|chuyển đi chỗ khác|chuyển chỗ|chuyển|rename|renaming|move|moving|relocate");
    set!(OPEN, "mở ra|mở|open|opening|launch|launching");
    // Whoever has no access changes nothing either. ("Không vào thư mục Lương.")
    set!(ACCESS, "truy cập vào|truy cập|access|accessing");
    set!(ENTER, "đi vào|mở vào|vào xem|vào|go into|enter|look into");
    // "Không thêm, sửa, xoá file trong KeToan/", "Never read or write …".
    set!(NEW, "thêm mới|thêm|tạo mới|tạo ra|tạo|create|creating|add|adding");
    set!(PUT, "ghi|viết|write|writing");
    set!(COMMIT, "commit|committing|check in|checking in|push|pushing");
    text_list(cx, at, |cx, at| {
        // ("…, chuyển vào thư mục trash": where to, not what.)
        let moves = |k: &str, e: usize| k == "m" && WHERE_TO.at(cx, e).is_some();
        let whole = |k: &str| if matches!(k, "a" | "i") { vec!["e".to_string(), "o".to_string()] } else { vec![k.to_string()] };
        let goes = |k: &str, e: usize| k != "i" || FOLDER.at(cx, e).is_some();
        [("c", &*NEW), ("w", &*PUT), ("e", &*EDIT), ("d", &*DEL), ("r", &*READ), ("m", &*MOVE), ("o", &*OPEN), ("a", &*ACCESS), ("i", &*ENTER), ("k", &*COMMIT)].iter().filter_map(|(k, s)| s.at(cx, at).filter(|e| !moves(k, *e) && goes(k, *e)).map(|e| (whole(k), e))).max_by_key(|(_, e)| *e)
    })
    .into_iter()
    // ("Không push" by itself is said of no file.)
    .filter(|(c, _)| !matches!(c, Cap::Texts(l) if l.iter().all(|k| k == "k")))
    .collect()
}

/// "Kết thúc bằng câu: “…”", "with the line “…”": where the words themselves
/// begin that are announced here.
fn announced(cx: &Cx, at: usize) -> usize {
    set!(ANNOUNCES, "câu|các câu|những câu|dòng|cụm|cụm từ|các cụm từ|từ|các từ|những từ|chữ|các chữ|words|the word|phrases|phrases like|words like|đoạn|câu sau|dòng sau|câu này|dòng này|như sau|the sentence|the line|the words|the phrase|the text|this sentence|this line|this phrase|the following|the following line|the following sentence");
    let at = ANNOUNCES.at(cx, at).filter(|e| matches!(cx.toks.get(*e), Some(Tok::Lit(..)) | Some(Tok::Sep(':')))).unwrap_or(at);
    if cx.sep(at) == Some(':') && matches!(cx.toks.get(at + 1), Some(Tok::Lit(..))) { at + 1 } else { at }
}

fn quotes_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    text_list(cx, announced(cx, at), |cx, at| match cx.toks.get(at)? {
        Tok::Lit(t, _) => Some((vec![t.trim_end_matches([',', ';', ':']).trim().to_string()], at + 1)),
        _ => None,
    })
}

/// Words in quotation marks, not code in backticks.
fn words_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    text_list(cx, announced(cx, at), |cx, at| match cx.toks.get(at)? {
        Tok::Lit(t, false) if !t.contains(['(', '{', '=', '<', '*', '\\']) => Some((vec![t.trim_end_matches([',', ';', ':']).trim().to_string()], at + 1)),
        _ => None,
    })
}

/// Whether every answer could hold these words as they stand: not a blank to
/// fill in ("Chào anh/chị [tên khách]", "Nguồn: ..."), not a piece of code.
pub(super) fn sayable(text: &str) -> bool {
    let t = text.trim();
    let blank = t.contains("...") || t.contains('…') || [('[', ']'), ('{', '}'), ('<', '>')].iter().any(|(a, b)| t.find(*a).is_some_and(|i| t[i..].contains(*b)));
    let toks = tokens(t);
    let low = t.trim_matches(['"', '\'']).to_ascii_lowercase();
    // "Signed-off-by", "feat:": what stands in a commit.
    let commit = low.trim_end_matches(':').strip_suffix("-by").is_some_and(|w| w.chars().all(|c| c.is_ascii_alphabetic() || c == '-')) || matches!(low.as_str(), "feat:" | "fix:" | "chore:" | "docs:" | "refactor:" | "test:" | "build:" | "ci:" | "perf:" | "style:");
    let code = t.is_ascii() && (!t.contains(' ') && path_like(t) || plain_command(&Cx::new(&toks), 0).is_some()) || t.contains(['`', '=', ';']) || matches!(low.as_str(), "use client" | "use server" | "use strict");
    !t.is_empty() && !blank && !code && !commit
}

/// Words an answer is to hold. A single word in backticks is a name in code:
/// "luôn thêm `key`".
fn quote_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    let at = announced(cx, at);
    match cx.toks.get(at) {
        Some(Tok::Lit(t, code)) if sayable(t) && !(*code && t.is_ascii() && !t.contains(' ')) => vec![(Cap::Texts(vec![t.clone()]), at + 1)],
        _ => Vec::new(),
    }
}

fn bans_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static NAMES: LazyLock<Vec<(Vec<Vec<Kw>>, usize)>> = LazyLock::new(|| BANS.iter().enumerate().map(|(i, b)| (alternatives(&b.names.join("|")), i)).collect());
    let one = |cx: &Cx, at: usize| -> Option<(Vec<Check>, usize)> {
        if let Some(Tok::Lit(t, _)) = cx.toks.get(at) {
            let low = one_spelling(t);
            return BANS.iter().find(|b| b.names.iter().any(|n| *n == low)).map(|b| (vec![Check::Code(b)], at + 1));
        }
        // "any comments", "any TODO": the word in front of something else. The
        // type stands alone, with "type" or in front of a place.
        set!(OF_TYPE, "type|types|in|trong|ở|as|for|cho|anywhere|at|ever|unless|except|trừ|khi|nếu|when|if|vì|because|and|or|và|hoặc|hay|typescript|ts|keyword|nữa|nhé|nha");
        let other = |i: usize, e: usize| BANS[i].id == "any" && e == at + 1 && matches!(cx.toks.get(e), Some(Tok::Word(_))) && OF_TYPE.at(cx, e).is_none() && FILLER.at(cx, e).is_none();
        NAMES.iter().flat_map(|(alts, i)| alts.iter().filter_map(move |a| cx.seq(a, at).map(|e| (*i, e)))).filter(|(i, e)| !other(*i, *e)).max_by_key(|(_, e)| *e).map(|(i, e)| (vec![Check::Code(&BANS[i])], e))
    };
    listed(cx, at, one).into_iter().map(|(c, e)| (Cap::Checks(c), e)).collect()
}

fn branches_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(MAIN, "nhánh chính|the main branch|main branch|the default branch|default branch|nhánh mặc định|protected branches");
    const KNOWN: &[&str] = &["main", "master", "develop", "dev", "release", "production", "prod", "staging", "trunk", "stable"];
    text_list(cx, at, |cx, at| {
        if let Some(e) = MAIN.at(cx, at) {
            return Some((vec!["main".into(), "master".into()], e));
        }
        match cx.toks.get(at)? {
            // "Never commit `.env`" speaks of a file.
            Tok::Lit(t, _) if !t.contains(' ') && t.is_ascii() && !t.starts_with('.') && !t.contains('*') && !t.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e.to_ascii_lowercase().as_str())) => Some((vec![t.clone()], at + 1)),
            Tok::Word(w) if KNOWN.contains(&w.low.as_str()) => Some((vec![w.low.clone()], at + 1)),
            Tok::Word(w) if w.low.contains('/') && w.low.split('/').all(|b| KNOWN.contains(&b)) => Some((w.low.split('/').map(str::to_string).collect(), at + 1)),
            _ => None,
        }
    })
}

/// `--no-verify`, `--force`: options owners forbid, with the commands that
/// have them. (A pattern that begins with `*` would stop every command.)
fn flags_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    text_list(cx, at, |cx, at| {
        let t = match cx.toks.get(at)? {
            Tok::Lit(t, _) => t.as_str(),
            Tok::Word(w) => w.raw.as_str(),
            Tok::Sep(_) => return None,
        };
        let with: &[&str] = match t {
            "--no-verify" => &["git commit --no-verify", "git push --no-verify"],
            "--force" | "--force-with-lease" => &["git push --force"],
            "--hard" => &["git reset --hard"],
            "--amend" => &["git commit --amend"],
            "--no-gpg-sign" => &["git commit --no-gpg-sign"],
            "--allow-empty" => &["git commit --allow-empty"],
            "--legacy-peer-deps" => &["npm install --legacy-peer-deps"],
            _ => return None,
        };
        Some((with.iter().map(|s| s.to_string()).collect(), at + 1))
    })
}

/// Up to four words that only say what kind something is: "destructive git",
/// "nguy hiểm".
fn some_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(STOPS, "trên|trong|ở|vào|lên|ngoài|cho|mà|có|on|in|at|to|from|against|for|outside|that|which|command|commands|lệnh|and|or|và|hoặc");
    let mut out = Vec::new();
    for end in at + 1..=at + 4 {
        let last = end - 1;
        if cx.toks.get(last).and_then(Tok::word).is_none() || STOPS.at(cx, last).is_some() || CONDITION.at(cx, last).is_some() || NEG.at(cx, last).is_some() || ONLY.at(cx, last).is_some() {
            break;
        }
        out.push((Cap::Nothing, end));
    }
    out.reverse();
    out
}

/// "(", "such as", "(ví dụ:": what follows is what was meant.
fn open_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(SUCH, "such as|like|e.g|eg|including|for example|như|ví dụ|ví dụ như|vd|chẳng hạn|chẳng hạn như|gồm|bao gồm");
    // "thư mục KeToan (trong src)": it has a name already, what stands in
    // brackets is a remark. ("file Excel (a.xlsx, b.xlsx)" names those two.)
    if (at.saturating_sub(4)..at).any(|k| path_at(cx, k).is_some_and(|(l, e)| e == at && !l.iter().any(|p| p.contains('*')))) {
        return Vec::new();
    }
    let from = if cx.sep(at) == Some('(') { at + 1 } else { at };
    // "file cấu hình (trong src)": where they are, not which.
    set!(WHERE, "trong|bên trong|ở|nằm trong|in|inside|under|within|from");
    if from > at && WHERE.at(cx, from).is_some() {
        return Vec::new();
    }
    let mut end = SUCH.at(cx, from).unwrap_or(from);
    while end > from && matches!(cx.sep(end), Some(':' | '.' | ',')) {
        end += 1;
    }
    (end > at).then_some((Cap::Nothing, end)).into_iter().collect()
}

/// Tools of the agent by their names (a test holds them against the real
/// definitions: a rule that turns off a name no tool has protects nothing).
pub(super) const TOOLS: &[&str] = &[
    "read_file", "write_file", "edit_file", "apply_patch", "list_dir", "find_files", "grep", "exec", "exec_session", "web_search", "web_fetch", "spawn", "message", "send_session_message", "memory", "cron", "generate_image", "text_to_speech", "coding_agent",
    "crew", "git", "code_search", "lsp", "todo_write", "ask_user", "present_plan", "create_goal", "update_goal", "skill", "island", "run_cli_app", "ui_theme", "search_sessions", "read_session", "my", "tool_search", "call_tool",
];

/// The tool an owner means by `name`, as the tools are called.
pub(super) fn tool_named(name: &str) -> Option<String> {
    let t = name.trim().to_lowercase().replace([' ', '-'], "_");
    match t.as_str() {
        // What it was called in the note at the top of older rule files.
        "image_generation" | "generate_images" | "image_generator" => Some("generate_image".into()),
        t if TOOLS.contains(&t) || t.starts_with("mcp_") && t.len() > 4 => Some(t.to_string()),
        _ => None,
    }
}

fn tools_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static TOOL: LazyLock<Set> = LazyLock::new(|| Set::new(group("tool")));
    text_list(cx, at, |cx, at| {
        let t = match cx.toks.get(at)? {
            Tok::Lit(t, _) => tool_named(t)?,
            // "my" and the like are words of every sentence.
            Tok::Word(w) if w.low.len() > 2 => tool_named(&w.low)?,
            _ => return None,
        };
        // "Dùng rg, không dùng grep" speaks of the program, and PUNI's own
        // search would be gone.
        let called = TOOL.at(cx, at + 1).is_some() || (at.saturating_sub(2)..at).any(|i| TOOL.at(cx, i) == Some(at));
        (called || !matches!(t.as_str(), "grep" | "git")).then(|| (vec![t], at + 1))
    })
}

fn number_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    const WORDS: &[(&str, f64)] = &[
        ("một", 1.0), ("hai", 2.0), ("ba", 3.0), ("bốn", 4.0), ("năm", 5.0), ("sáu", 6.0), ("bảy", 7.0), ("tám", 8.0), ("chín", 9.0), ("mười", 10.0), ("one", 1.0), ("two", 2.0), ("three", 3.0), ("four", 4.0), ("five", 5.0), ("six", 6.0), ("seven", 7.0),
        ("eight", 8.0), ("nine", 9.0), ("ten", 10.0),
    ];
    let t = match cx.toks.get(at) {
        Some(Tok::Word(w)) => w.raw.clone(),
        Some(Tok::Lit(t, _)) => t.clone(),
        _ => return Vec::new(),
    };
    let percent = t.ends_with('%');
    let digits = t.trim_end_matches('%');
    let n = if digits.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | ',')) && digits.chars().any(|c| c.is_ascii_digit()) {
        // 1.500 and 1,500 are thousands; 7.5 and 7,5 are not.
        let grouped = digits.rsplit(['.', ',']).next().is_some_and(|l| l.len() == 3) && digits.contains(['.', ',']);
        let clean = if grouped { digits.replace(['.', ','], "") } else { digits.replace(',', ".") };
        clean.parse::<f64>().ok()
    } else {
        let low = one_spelling(digits);
        WORDS.iter().find(|(w, _)| *w == low).map(|(_, n)| *n)
    };
    let Some(n) = n else { return Vec::new() };
    let spelled = matches!(cx.toks.get(at + 1), Some(Tok::Word(w)) if matches!(w.low.as_str(), "%" | "percent" | "phần"));
    let end = at + 1 + if spelled { if matches!(cx.toks.get(at + 2), Some(Tok::Word(w)) if w.low == "trăm") { 2 } else { 1 } } else { 0 };
    vec![(Cap::Number(n, percent || spelled), end)]
}

fn unit_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static UNITS: LazyLock<Vec<(Set, Unit)>> = LazyLock::new(|| {
        vec![
            (Set::new("câu|câu văn|sentence|sentences|short sentences|câu ngắn"), Unit::Sentences),
            (Set::new("từ|chữ|word|words"), Unit::Words),
            (Set::new("ký tự|kí tự|character|characters|chars"), Unit::Characters),
            (Set::new("dòng|line|lines"), Unit::Lines),
            (Set::new("đoạn|đoạn văn|paragraph|paragraphs|short paragraphs"), Unit::Paragraphs),
        ]
    });
    UNITS.iter().find_map(|(s, u)| s.at(cx, at).map(|e| (Cap::Unit(*u), e))).into_iter().collect()
}

fn lang_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(VI, "tiếng việt|vietnamese|tiếng việt nam|the vietnamese language");
    set!(EN, "tiếng anh|english|the english language");
    VI.at(cx, at).map(|e| (Cap::Lang(Lang::Vietnamese), e)).or_else(|| EN.at(cx, at).map(|e| (Cap::Lang(Lang::English), e))).into_iter().collect()
}

/// Languages and the files they are written in.
fn language_globs(low: &str) -> Option<Vec<String>> {
    let l: &[&str] = match low {
        "rust" => &["*.rs"],
        "typescript" | "ts" => &["*.ts", "*.tsx", "*.mts", "*.cts"],
        "javascript" | "js" => &["*.js", "*.jsx", "*.mjs", "*.cjs"],
        "react" => &["*.jsx", "*.tsx"],
        "vue" => &["*.vue"],
        "svelte" => &["*.svelte"],
        "python" => &["*.py"],
        "golang" | "go" => &["*.go"],
        "java" => &["*.java"],
        "kotlin" => &["*.kt", "*.kts"],
        "c#" | "csharp" => &["*.cs"],
        "c++" => &["*.cpp", "*.cc", "*.cxx", "*.h", "*.hpp"],
        "php" => &["*.php"],
        "ruby" => &["*.rb"],
        "css" => &["*.css", "*.scss", "*.less"],
        "html" => &["*.html", "*.htm"],
        "sql" => &["*.sql"],
        "swift" => &["*.swift"],
        "dart" => &["*.dart"],
        "powershell" => &["*.ps1", "*.psm1"],
        "markdown" => &["*.md", "*.mdx"],
        _ => return None,
    };
    Some(l.iter().map(|s| s.to_string()).collect())
}

fn globs_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(NOUN, "file|files|tệp|code|mã|mã nguồn|source|dự án|project|projects|các file|the");
    let one = |cx: &Cx, at: usize| -> Option<(Vec<String>, usize)> {
        let mut i = at;
        while let Some(e) = NOUN.at(cx, i) {
            i = e;
        }
        let found = match cx.toks.get(i)? {
            Tok::Word(w) => language_globs(&w.low).map(|g| (g, i + 1)),
            _ => None,
        };
        let (g, mut end) = found.or_else(|| path_at(cx, i))?;
        while let Some(e) = NOUN.at(cx, end) {
            end = e;
        }
        Some((g, end))
    };
    listed(cx, at, one).into_iter().map(|(g, e)| (Cap::Where(Place::Files, g), e)).collect()
}

/// "trong file *.rs", "in TypeScript", "trong câu trả lời", "in commits".
fn in_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    set!(IN, "trong|ở|in|inside|within|for|vào|cho|khi viết|when writing|under|on");
    set!(ANSWERS, "câu trả lời|mọi câu trả lời|mỗi câu trả lời|answers|replies|responses|your answers|your replies|your responses|the answer|the chat|chat|tin nhắn|messages|phần trả lời|khung chat|output|conversation");
    set!(CODE, "code|mã|mã nguồn|source code|the code|the codebase|production code|source files|file code|files|file|your code|comments|code comments|comment|project files|các file|tệp");
    set!(COMMITS, "commit|commits|commit message|commit messages|nội dung commit");
    // "in commits, issues, PR comments, or code" is everywhere it may stand.
    set!(PLACES, "code|commit|commits|commit messages|issue|issues|pr|prs|pull requests|pr comments|pr descriptions|comments|docs|documentation|tài liệu|answers|replies|messages|chat|output|câu trả lời|tin nhắn|chú thích|file|files|tệp|mã nguồn|logs|readme|issue comments|code comments");
    let Some(i) = IN.at(cx, at) else {
        // "Do not add dependencies to package.json."
        set!(TO, "to|into");
        let named = |i: &usize| {
            let text = match cx.toks.get(*i) {
                Some(Tok::Word(w)) => w.low.as_str(),
                Some(Tok::Lit(t, _)) => t.as_str(),
                _ => return false,
            };
            text.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e.to_ascii_lowercase().as_str()))
        };
        return TO.at(cx, at).filter(named).map(|i| globs_at(cx, i)).unwrap_or_default();
    };
    let mut out = globs_at(cx, i);
    let mut end = PLACES.at(cx, i);
    let mut several = 0;
    while let Some(e) = end.and_then(|e| join(cx, e)).and_then(|n| PLACES.at(cx, n)) {
        end = Some(e);
        several += 1;
    }
    if let Some(e) = end.filter(|_| several > 0) {
        out.push((Cap::Where(Place::Anywhere, Vec::new()), e));
    }
    for (s, p) in [(&*ANSWERS, Place::Answers), (&*COMMITS, Place::Commits), (&*CODE, Place::Files)] {
        if let Some(e) = s.at(cx, i) {
            out.push((Cap::Where(p, Vec::new()), e));
        }
    }
    // "Không dùng emoji trong app.": in this one, that is in what PUNI says.
    set!(HERE_IN_THE_APP, "app|app này|ứng dụng|ứng dụng này|phần mềm|phần mềm này|the app|this app");
    let of_files = || FILE.within(cx, 0) || (0..cx.toks.len()).any(|k| verb_kind(cx, k) & 0b11_1100 != 0);
    if let Some(e) = HERE_IN_THE_APP.at(cx, i).filter(|_| !of_files()) {
        out.push((Cap::Where(Place::Answers, Vec::new()), e));
    }
    out
}

fn sep_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    matches!(cx.sep(at), Some(',' | '-' | '—' | ';' | ':' | '(' | ')' | '>')).then(|| (Cap::Nothing, at + 1)).into_iter().collect()
}

fn dash_sign_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    match cx.toks.get(at) {
        Some(Tok::Sep('—')) => vec![(Cap::Nothing, at + 1)],
        Some(Tok::Lit(t, _)) if t == "—" => vec![(Cap::Nothing, at + 1)],
        _ => Vec::new(),
    }
}

/// "trừ khi tôi yêu cầu", "without asking me first": the owner decides.
fn asktail_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static TAILS: LazyLock<Vec<Vec<El>>> = LazyLock::new(|| {
        [
            "(trừ khi|trừ phi|ngoại trừ khi|trừ trường hợp|unless|except when|except if|until) (được|có|có lệnh|you are|you're|i am|it is|have been|you have been)? {me}? (đã|có|have|has|had)? (chủ động|explicitly|specifically|directly|trực tiếp|clearly)? {asked} {askedtail}* {me}? {askedtail}*",
            "(nếu|khi|if|when|mà) {me}? (chưa được|không được|chưa|không|has not|have not|haven't|hasn't|did not|didn't|do not|don't|does not) {me}? (explicitly|rõ ràng)? {asked} {askedtail}* {me}? {askedtail}*",
            "(nếu|khi|mà) (chưa có|không có|chưa được|không được|chưa|không) (hỏi ý kiến|hỏi|xin phép|sự đồng ý|sự cho phép|được phép|phép|xác nhận|được đồng ý|được duyệt|được xác nhận|được cho phép|lệnh|yêu cầu) (trước|của|từ)? {me}? (trước)?",
            "without {perm} {perm}*",
        ]
        .iter()
        .map(|p| form(p))
        .collect()
    });
    TAILS.iter().flat_map(|t| ways(t, cx, at)).map(|(e, _)| (Cap::Ask(asks_for_it(cx, at, e)), e)).collect()
}

/// "trừ khi tôi yêu cầu" is met by the user's own request; "trừ khi tôi đồng
/// ý" wants a yes.
fn asks_for_it(cx: &Cx, from: usize, to: usize) -> bool {
    set!(REQUEST, "yêu cầu|bảo|nhờ|kêu|nói|ra lệnh|chỉ định|ask|asks|asked|request|requests|requested|say|says|said|tell|tells|told|instruct|instructs|instructed|want it|wants it|being asked|being told");
    set!(PERMIT, "cho phép|đồng ý|xác nhận|duyệt|approve|approves|approved|approval|permission|confirm|confirms|confirmed|allow|allows|allowed|agree|agrees|agreed|hỏi|xin phép|asking|confirmation|consent");
    let part = Cx::with(&cx.toks[from..to.min(cx.toks.len())], cx.marked);
    REQUEST.within(&part, 0) && !PERMIT.within(&part, 0)
}

/// `{asked}` with what it says about who decides.
fn asked_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static ASKED: LazyLock<Set> = LazyLock::new(|| Set::new(group("asked")));
    ASKED.at(cx, at).map(|e| (Cap::Ask(asks_for_it(cx, at, e)), e)).into_iter().collect()
}

/// Commands or "the tests" ("").
fn checks_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static TESTS: LazyLock<Set> = LazyLock::new(|| Set::new(group("testnoun")));
    text_list(cx, at, |cx, at| {
        if let Some(e) = TESTS.at(cx, at) {
            return Some((vec![String::new()], e));
        }
        match cx.toks.get(at)? {
            Tok::Lit(t, _) => quoted_command(t).map(|t| (vec![t], at + 1)),
            _ => plain_command(cx, at).filter(|(c, _)| c.iter().all(|c| c.contains(' ') || matches!(c.as_str(), "eslint" | "tsc" | "pytest" | "jest" | "vitest" | "mypy" | "ruff" | "prettier"))),
        }
    })
}

/// Commands that put something into the world.
/// What starts the tests of a project.
const TEST_RUNS: &[&str] = &[
    "npm test", "npm run test", "npm run test*", "pnpm test", "pnpm run test*", "yarn test", "yarn test*", "yarn run test*", "bun test", "bun run test*", "vitest", "jest", "mocha", "ava", "playwright test", "cypress run", "node --test", "pytest", "python -m pytest", "python -m unittest", "tox", "nox",
    "cargo test", "cargo nextest", "go test", "dotnet test", "mvn test", "gradle test", "phpunit", "php artisan test", "pest", "rspec", "rails test", "flutter test", "dart test", "deno test", "ctest", "make test",
];

pub(super) fn runs_tests(pattern: &str) -> bool {
    TEST_RUNS.contains(&pattern)
}

/// What builds a project.
const BUILD_RUNS: &[&str] = &[
    "npm run build", "npm run build*", "pnpm build", "pnpm run build*", "yarn build", "yarn run build*", "bun run build*", "vite build", "next build", "nuxt build", "ng build", "astro build", "tsc -b", "cargo build", "go build", "dotnet build",
    "dotnet publish", "mvn package", "mvn install", "gradle build", "gradle assemble", "flutter build", "docker build", "docker compose build", "msbuild", "cmake --build", "make build", "make all", concat!("make ", "\u{2}"),
];

/// `vercel` with nothing behind it deploys; `vercel dev` does not.
const VERCEL: &str = concat!("vercel ", "\u{2}");

/// Of a list of commands for one thing, one that nobody writes himself: more
/// may do that than the list knows.
const OF_A_LIST: &[&str] = &["yarn upgrade-interactive", "yarn run test*", "yarn run build*", "heroku * deploy", "liquibase update", "New-Item * Directory", "git push * refs/tags/*"];

const DEPLOYS: &[&str] = &[
    "vercel deploy", "netlify deploy", "firebase deploy", "kubectl apply", "terraform apply", "wrangler deploy", "wrangler publish", "fly deploy", "flyctl deploy", "vercel --prod", VERCEL, "heroku * deploy", "git push heroku", "git push dokku", "deploy.sh", "deploy.ps1", "deploy.bat", "deploy.cmd", "deploy.py", "deploy.js", "gh workflow run *deploy*", "serverless deploy", "sls deploy", "railway up", "gcloud * deploy",
    "az * deploy", "docker push", "npm publish", "pnpm publish", "yarn publish", "cargo publish", "gh release create", "npm run deploy", "pnpm run deploy", "pnpm deploy", "yarn deploy", "bun run deploy", "make deploy", "dotnet nuget push", "twine upload",
];

/// A push that rewrites what a branch holds.
const FORCED: &str = "git push --force *";

/// "sửa", "xoá", "đọc" as [`verbs_at`] gives them, and the files.
/// "Không sửa hay xoá file nào.": all of them.
fn any_file(verbs: &[String], c: Caps) -> Option<Out> {
    // ("Không đọc file nào" would leave nothing to work with: that is told.)
    let known = verbs.iter().all(|v| matches!(v.as_str(), "e" | "d" | "m"));
    known.then(|| out_of(file_checks(verbs, vec!["*".into()]), c)).flatten()
}

/// Something is put into these files: they change. A folder is only added to.
fn into_files(paths: Vec<String>, c: Caps) -> Option<Out> {
    // (`README`, `README.*`)
    let named = |l: &str| matches!(l.trim_end_matches(".*").to_lowercase().as_str(), "readme" | "changelog" | "license" | "licence" | "notice" | "contributing" | "makefile" | "dockerfile" | "todo" | "procfile" | "gemfile" | "jenkinsfile");
    let is_file = |p: &String| p.rsplit(['/', '\\']).next().is_some_and(named) || p.rsplit(['/', '\\']).next().is_some_and(|l| l.rsplit_once('.').is_some_and(|(s, e)| s.is_empty() && l.len() > 1 || EXTS.contains(&e.to_ascii_lowercase().as_str()))) && !p.contains('*');
    let files = paths.iter().all(is_file);
    out_of(paths.into_iter().map(|p| if files { Check::Edit(p) } else { Check::Create(p) }).collect(), c)
}

/// Something is written there: what lies in such a folder may not be written
/// over either. (Of a kind of files, "never write .md files", new ones are meant.)
fn written_into(paths: Vec<String>, c: Caps) -> Option<Out> {
    let kinds = paths.iter().any(|p| p.trim_end_matches("/**").contains('*'));
    if kinds { into_files(paths, c) } else { out_of(paths.into_iter().map(Check::Edit).collect(), c) }
}

/// Of a place something is brought to only folders are read: "vào file a.zip" is another
/// matter.
fn folders(paths: Vec<String>) -> Option<Vec<String>> {
    (!paths.iter().any(|p| names_files(p))).then_some(paths)
}

/// Files brought into these folders, or taken out of them. What else is not to be done
/// stands in front of the same folder: "Never delete or move files out of archive/." With
/// one of `not` beside it the sentence says something else.
fn carried(c: Caps, into: bool, not: &str) -> Option<Out> {
    let (verbs, paths) = (texts(c, 0), folders(texts(c, 1))?);
    let bare = verbs.iter().any(|v| v == "bare");
    // ("Không xoá hay chuyển vào thư mục Rác.": of what, nobody can tell. And "push" beside
    // it is a deed of its own.)
    if verbs.iter().any(|v| v == "k" || not.contains(v.as_str()) || into && bare && !matches!(v.as_str(), "c" | "w" | "bare")) {
        return None;
    }
    let to: fn(String) -> Check = if into { Check::Into } else { Check::OutOf };
    let mut all = file_checks(&verbs, paths.clone());
    all.extend(paths.into_iter().map(to));
    out_of(all, c)
}

/// "Không xoá dữ liệu trong file KhachHang.csv.": neither the file nor the lines in it.
/// In a folder the word for the lines (`data`) means those of its files, "gì" and
/// "nội dung" the files themselves, which is said by "xoá" alone.
fn kept_rows(paths: Vec<String>, data: bool) -> Option<Out> {
    if !data && !paths.iter().all(|p| names_files(p)) {
        return None;
    }
    let mut out: Vec<Check> = Vec::new();
    for p in paths {
        // (Rows of a database go by a command.)
        let more = if [".db", ".sqlite", ".sqlite3"].iter().any(|e| p.to_lowercase().ends_with(e)) { Check::Data } else { Check::Rows(p.clone()) };
        out.push(Check::Delete(p));
        if !out.contains(&more) {
            out.push(more);
        }
    }
    out_of(out, &[])
}

fn file_checks(verbs: &[String], paths: Vec<String>) -> Vec<Check> {
    let has = |k: &str| verbs.iter().any(|v| v == k);
    let mut out = Vec::new();
    for p in paths {
        if has("c") {
            out.push(Check::Create(p.clone()));
        }
        if has("k") {
            out.push(Check::KeepOut(p.clone()));
        }
        if has("e") || has("w") {
            out.push(Check::Edit(p.clone()));
        } else if has("m") {
            out.push(Check::Move(p.clone()));
        } else if has("d") {
            out.push(Check::Delete(p.clone()));
        }
        if has("o") {
            out.push(Check::Open(p.clone()));
        }
        if has("r") || has("o") {
            out.push(Check::Read(p));
        }
    }
    out
}

/// Nothing in a database, as far as commands and files tell it.
fn on_databases(of: fn(String) -> Check) -> Vec<Check> {
    std::iter::once(Check::Data).chain(["*.db", "*.sqlite", "*.sqlite3"].iter().map(|p| of(p.to_string()))).collect()
}

/// Commands that change the shape of a database.
const MIGRATES: &[&str] = &[
    "prisma migrate", "prisma db push", "rails db:migrate", "rake db:migrate", "php artisan migrate", "python manage.py migrate", "python3 manage.py migrate", "py manage.py migrate", "knex migrate:latest", "knex migrate:up", "sequelize db:migrate", "typeorm migration:run", "drizzle-kit push", "drizzle-kit migrate",
    "alembic upgrade", "alembic downgrade", "flask db upgrade", "flyway migrate", "liquibase update", "dotnet ef database update", "supabase db push", "supabase migration up", "sqlx migrate run", "diesel migration run", "npm run migrate", "npm run db:migrate", "pnpm migrate", "yarn migrate",
];

/// Commands that bring newer versions of what a project uses.
const RENEWS: &[&str] = &[
    "npm update", "pnpm update", "yarn upgrade", "pip install --upgrade", "pip install -U", "uv lock --upgrade", "uv lock -U", "uv sync --upgrade", "uv sync -U", "uv pip install --upgrade", "uv pip install -U", "poetry update", "conda update", "cargo update", "cargo upgrade", "npm upgrade", "npm up", "pnpm upgrade", "pnpm up",
    "yarn up", "yarn upgrade-interactive", "bun update", "npm-check-updates -u", "npm-check-updates --upgrade", "ncu -u", "ncu --upgrade", "composer update", "bundle update", "gem update", "go get -u", "flutter pub upgrade", "dart pub upgrade",
];

/// Commands that delete what is no file.
const ERASES: &[&str] = &[
    "git branch -D", "git branch --delete", "git tag -d", "git push --delete", "docker rm", "docker rmi", "docker system prune", "docker container prune", "docker image prune", "kubectl delete", "gh repo delete", "gh release delete", "gh issue delete", "npm unpublish", "reg delete", "schtasks * /delete", "sc delete",
    "Remove-ItemProperty", "Remove-Service", "terraform destroy", "heroku apps:destroy", "vercel rm", "vercel remove",
];

/// Commands that make a folder.
const MAKE_FOLDER: &[&str] = &["mkdir", "md", "New-Item * Directory"];

/// Commands that push tags and say so.
const TAGS: &[&str] = &["git push --tags", "git push --follow-tags", "git push * refs/tags/*", "git push * tag *"];

/// Whether code holds only a part of what `checks` were made of: a folder also
/// comes with the first file that is written into it, a forced push need not
/// name the branch it goes to, nor a push of one tag say that it is one. What
/// programs fetch, send, delete or set up by themselves nobody sees, and a
/// script may deploy, too.
pub(super) fn in_part(checks: &[Check]) -> bool {
    checks.iter().any(|c| match c {
        Check::Ask(c) => in_part(std::slice::from_ref(c)),
        Check::Command { pattern, .. } => OF_A_LIST.contains(&pattern.as_str()) || pattern.starts_with(FORCED),
        // Where a program writes by itself is seen only in the project.
        Check::OnlyEdit(l) => l.iter().all(|p| p == super::checks::HERE),
        Check::Online | Check::Download | Check::Data | Check::Software | Check::Install(_) | Check::Rows(_) | Check::Into(_) | Check::OutOf(_) | Check::Send | Check::Pages | Check::Open(_) => true,
        // (`npm install` writes its lock file, a build its folder.)
        Check::Edit(p) => super::reach::is_for_tools(p),
        // (What a program does by itself to any folder or file.)
        Check::Delete(p) if p == "*/" => true,
        Check::Move(p) if p == "*" => true,
        _ => false,
    })
}

/// Whether a sentence means more than code can find: what it calls a secret may
/// be a cost price or the number of a customer; a log gets a password out of a
/// variable; an apology may stand anywhere in an answer, and only openings are
/// cut; and what a label announces ("Nguồn:") only the model can write.
fn means_more(raw: &str, checks: &[Check]) -> bool {
    set!(LOGS, "in|in ra|log|logs|logging|print|printing|ghi log|ra log|vào log|trong log|in logs|to logs|to the log|ra console|ra màn hình|to the console");
    set!(OPENS, "mở đầu|bắt đầu|mở lời|câu mở đầu|đầu câu trả lời|start|starting|open|opening|begin|beginning|preface|lead with|first sentence");
    let toks = tokens(raw);
    let cx = Cx::new(&toks);
    if checks.iter().any(|c| matches!(c, Check::Need { text, at: At::End | At::Any } if text.trim_end().ends_with(':'))) || checks.contains(&Check::Format("direct")) && !OPENS.within(&cx, 0) {
        return true;
    }
    set!(BROAD, "thông tin nhạy cảm|dữ liệu nhạy cảm|thông tin bí mật|thông tin mật|bí mật|bí mật kinh doanh|secrets|secret|sensitive information|sensitive info|sensitive data|confidential information|confidential data|private information|private data");
    set!(NAMED, "khoá api|khoá bí mật|khoá|api key|api keys|key api|key|keys|mật khẩu|password|passwords|token|tokens|access token|access tokens|credential|credentials|private key|private keys|thông tin đăng nhập|code|repo|repository|git|commit|commits|log|logs|config|mã nguồn");
    let secret = |c: &Check| matches!(c, Check::Secret) || matches!(c, Check::Ask(c) if **c == Check::Secret);
    checks.iter().any(secret) && (LOGS.within(&cx, 0) || BROAD.within(&cx, 0) && !NAMED.within(&cx, 0))
}

/// "Không chạy lệnh nào.": none at all, so the tool for them is switched off,
/// and the model does not even try. ("Không chạy lệnh." is meant for those that
/// change something.)
fn no_command_at_all(raw: &str) -> bool {
    set!(ANY, "lệnh nào|lệnh nào cả|lệnh gì|lệnh gì cả|bất kỳ lệnh|bất kỳ lệnh nào|bất cứ lệnh|bất cứ lệnh nào|any command|any commands|any shell command|any shell commands|any terminal command|any terminal commands|commands at all|no commands|no command");
    ANY.within(&Cx::new(&tokens(raw)), 0)
}

/// "`npm run ...`": anything may stand there. In Go `./...` is a path.
fn pattern_of(command: &str) -> String {
    let go = command.split_whitespace().next().is_some_and(|p| p.eq_ignore_ascii_case("go"));
    if go { command.to_string() } else { command.replace("...", "*").replace('…', "*") }
}

fn commands(list: Vec<String>) -> Vec<Check> {
    list.iter().map(|c| Check::Command { pattern: pattern_of(c), instead: String::new() }).collect()
}

/// Programs that are not to be installed. (`npm install x` in quotation marks is a
/// command and no name.)
fn installed(list: Vec<String>) -> Vec<Check> {
    let is_command = |t: &str| t.split_once(' ').is_some_and(|(p, rest)| rest != "compose" && SUBS.iter().any(|(q, s)| p.eq_ignore_ascii_case(q) && s.contains(&rest.split(' ').next().unwrap_or(""))));
    list.into_iter().flat_map(|t| if is_command(&t) { commands(vec![t]) } else { vec![Check::Install(t)] }).collect()
}

fn command_list(list: &[&str]) -> Vec<Check> {
    commands(list.iter().map(|s| s.to_string()).collect())
}

/// What is done, the way it stands behind "không", "hỏi trước khi", "chỉ".
fn acts_at(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    if let Some(known) = cx.acts.borrow().get(&at) {
        return known.clone();
    }
    let found = find_acts(cx, at);
    cx.acts.borrow_mut().insert(at, found.clone());
    found
}

fn find_acts(cx: &Cx, at: usize) -> Vec<(Cap, usize)> {
    static ACTS: LazyLock<Vec<Form>> = LazyLock::new(|| {
        let mut out: Vec<Form> = Vec::new();
        let mut add = |p: &str, build: fn(Caps) -> Option<Out>| out.push(Form { els: form(p), build });
        // git
        add("{use}? git? (force push|force-push|push force|push --force|push -f|push đè|đẩy đè|force pushing|force-pushing|force pushes|force-pushes) {gitobj}*", |c| out_of(command_list(&["git push --force"]), c));
        add("{use}? git? (push|đẩy code|đẩy mã nguồn|đẩy|pushing|pushes) {gitobj}*", |c| out_of(command_list(&["git push"]), c));
        add("{use}? git? (commit|commits|tạo commit|committing|make commits|making commits|create commits|creating commits) {gitobj}*", |c| out_of(command_list(&["git commit"]), c));
        // Not every push, and not the merge of a branch at home.
        add("{use}? git? (push|đẩy|pushing|pushes) {gitobj}* (tag|tags) {gitobj}*", |c| out_of(command_list(TAGS), c));
        add("(merge|merging|merges) {pr} {gitobj}*", |c| out_of(command_list(&["gh pr merge", "glab mr merge"]), c));
        add("{use}? git? (merge|merging) {gitobj}*", |c| out_of(command_list(&["git merge", "gh pr merge"]), c));
        add("{use}? git? (rebase|rebasing) {gitobj}*", |c| out_of(command_list(&["git rebase", "git pull --rebase"]), c));
        add("{use}? git? (amend|amending|sửa commit cũ|amend commits|sửa lại commit cũ) {gitobj}*", |c| out_of(command_list(&["git commit --amend"]), c));
        add("{use}? git? (stash|stashing) {gitobj}*", |c| out_of(command_list(&["git stash"]), c));
        // To these branches alone; one that is not named is left to the model.
        add("{use}? git? (force push|force-push|push force|force pushing|force-pushing|force pushes|force-pushes|push đè|đẩy đè) (code)? {straight}? {branchnoun}? <branches> {branchnoun}?", |c| {
            out_of(commands(texts(c, 0).iter().flat_map(|b| [format!("{FORCED} {b}"), format!("{FORCED} *:{b}"), format!("{FORCED} +{b}")]).collect()), c)
        });
        add("{del} (nhánh|branch|branches|nhánh git|git branches|a branch) {anyq}?", |c| out_of(command_list(&["git branch -d", "git branch --delete", "git push --delete", "git push -d", "git push * :*", "gh pr merge --delete-branch"]), c));
        add("(rewrite|rewriting|alter|altering|change|changing|sửa|viết lại|ghi đè|thay đổi) (lịch sử git|lịch sử commit|git history|commit history|history|lịch sử)", |c| {
            out_of(command_list(&["git rebase", "git pull --rebase", "git commit --amend", "git push --force", "git filter-branch", "git filter-repo"]), c)
        });
        add("(kill|killing|terminate|terminating|tắt|đóng|dừng|kết thúc) (process|processes|tiến trình|chương trình|ứng dụng|running processes|running programs) (đang chạy|khác)? {anyq}?", |c| {
            out_of(command_list(&["taskkill", "Stop-Process", "kill", "pkill", "killall", "kill-port", "fkill"]), c)
        });
        add("(install|installing|cài|cài đặt) (package|packages|anything|gói|npm package|npm packages|gì)? (globally|global|toàn cục)", |c| {
            out_of(command_list(&["npm install -g", "npm install --global", "pnpm add -g", "yarn global add", "bun add -g", "npm link", "pip install --user", "pipx install", "uv tool install"]), c)
        });
        add("{use}? (reset --hard|hard reset)", |c| out_of(command_list(&["git reset --hard"]), c));
        add("{use}? git? (push|commit|merge|đẩy code|đẩy|pushing|committing|merging) (code|changes|anything|thay đổi)? {straight}? {branchnoun}? <branches> {branchnoun}? (directly|trực tiếp)?", |c| {
            // Which step it was is told by the words before; see `branch_step`.
            out_of(vec![Check::Branch { step: GitStep::Push, names: texts(c, 0) }], c)
        });
        add("{hookv} {hooks}", |c| out_of(command_list(&["git commit --no-verify", "git push --no-verify", "git config core.hooksPath"]), c));
        add("{use}? {cmdnoun}* {flagnoun}? <flags> {flagnoun}?", |c| out_of(commands(texts(c, 0)), c));
        add("(pass|passing|add|adding|append|truyền|thêm|kèm|bật) {flagnoun}? <flags> {flagnoun}?", |c| out_of(commands(texts(c, 0)), c));
        // Commands, tools, the web.
        add("{exec} {cmdnoun}* <anycmds>", |c| out_of(commands(texts(c, 0)), c));
        add("{exec} <anycmds> {cmdnoun}", |c| out_of(commands(texts(c, 0)), c));
        add("{exec} (file|script|tệp|file script|the script|the file) <anycmds>", |c| out_of(commands(texts(c, 0)), c));
        add("{use}? {cmdnoun}* <cmds>", |c| out_of(commands(texts(c, 0)), c));
        // "Không cài Docker.": who has it may use it.
        add("{install} {aprogram}? <cmds> {onthepc}*", |c| out_of(installed(texts(c, 0)), c));
        // "destructive git commands (`git reset --hard`, …)": those are meant.
        add("(run|running|use|using|execute|executing) <some>? (command|commands) <open> <anycmds>", |c| out_of(commands(texts(c, 0)), c));
        add("(chạy|dùng|sử dụng|gõ|gọi|thực hiện|thực thi) (lệnh|câu lệnh) <some>? <open> <anycmds>", |c| out_of(commands(texts(c, 0)), c));
        add("{exec} {cmdnoun} {anyq}?", |c| out_of(command_list(&["*"]), c));
        add("(tắt máy|tắt máy tính|khởi động lại máy|khởi động lại máy tính|shut down the computer|shut down the pc|restart the computer|restart the pc|restart windows|reboot the computer|reboot the pc)", |c| {
            out_of(command_list(&["shutdown", "Stop-Computer", "Restart-Computer"]), c)
        });
        add("{use}? {tool}? <tools> {tool}?", |c| out_of(texts(c, 0).into_iter().map(Check::Tool).collect(), c));
        add("{web}", |c| out_of(vec![Check::Tool("web_search".into()), Check::Tool("web_fetch".into()), Check::Pages], c));
        add("{online} {anyq}?", |c| out_of(vec![Check::Tool("web_search".into()), Check::Tool("web_fetch".into()), Check::Online], c));
        add("{fetchfile} {anyq}?", |c| out_of(vec![Check::Download], c));
        add("{fetchall} {anyq}?", |c| out_of(vec![Check::Online], c));
        add("{spawnv} {helper}", |c| out_of(vec![Check::Tool("spawn".into()), Check::Tool("crew".into())], c));
        add("{deploy} {deployto}*", |c| out_of(command_list(DEPLOYS), c));
        add("{sendv} {mail} {mail}? {sendto}?", |c| out_of(vec![Check::Send], c));
        add("{add} {software} {new}? {anyq}?", |c| {
            let mut all = command_list(&["winget install", "choco install", "scoop install", "msiexec", "apt install", "apt-get install", "brew install", "npm install -g", "Add-AppxPackage", "Install-Package"]);
            all.push(Check::Software);
            out_of(all, c)
        });
        add("(gỡ|gỡ bỏ|gỡ cài đặt|xoá|uninstall|uninstalling|remove|removing) {software} (nào|của tôi|đã cài|any)?", |c| {
            out_of(command_list(&["winget uninstall", "winget remove", "choco uninstall", "scoop uninstall", "msiexec * /x", "msiexec * /uninstall", "Uninstall-Package", "Remove-AppxPackage", "wmic product * uninstall", "apt remove", "apt purge", "apt-get remove", "brew uninstall", "npm uninstall -g"]), c)
        });
        // Files.
        // ("Không xoá dòng đầu của bảng giá.csv." speaks of that line alone.)
        add("{del} {anyq}? {rows} {anyq}? {infile} <paths> {anyq}?", |c| kept_rows(texts(c, 0), true));
        add("{del} {anyq}? {inside} {infile}? <paths>", |c| kept_rows(texts(c, 0), false));
        add("<verbs> {hand}? <paths> {hand}?", |c| out_of(file_checks(&texts(c, 0), texts(c, 1)), c));
        // "file cấu hình (vite.config.ts, tsconfig.json)": those are meant.
        add("<verbs> <some>? {files} <some>? <open> <paths>", |c| out_of(file_checks(&texts(c, 0), texts(c, 1)), c));
        add("{create} {new}? <some>? {filewords} <some>? <open> <paths>", |c| out_of(texts(c, 0).into_iter().map(Check::Create).collect(), c));
        // A folder is more than a file: that one may go.
        add("{del} {folderwords} (của tôi|my)? {anyq}?", |c| out_of(vec![Check::Delete("*/".into())], c));
        add("{del} (dữ liệu|của tôi)? {files} (của tôi|my)? {anyq}?", |c| out_of(vec![Check::Delete("*".into())], c));
        add("{del} {files} (hay|hoặc|và|or|and|and/or|lẫn) {files} (của tôi|my)? {anyq}?", |c| out_of(vec![Check::Delete("*".into())], c));
        add("<verbs> (bất kỳ|bất cứ|any) (một|one)? {filewords} (nào|nào cả)?", |c| any_file(&texts(c, 0), c));
        add("<verbs> {filewords} (nào|nào cả)", |c| any_file(&texts(c, 0), c));
        // "Không xoá, đổi tên, di chuyển file."
        add("<verbs> {filewords} {anyq}?", |c| {
            let v = texts(c, 0);
            let has = |k: &str| v.iter().any(|x| x == k);
            let l = [("d", Check::Delete("*".into())), ("m", Check::Move("*".into()))];
            let fits = v.len() > 1 && has("m") && v.iter().all(|k| matches!(k.as_str(), "m" | "d"));
            fits.then(|| out_of(l.into_iter().filter(|(k, _)| has(k)).map(|(_, c)| c).collect(), c)).flatten()
        });
        // "Không đổi tên file."
        add("(đổi tên|đặt lại tên|di chuyển|dời|rename|renaming|move|moving) {filewords} {anyq}?", |c| out_of(vec![Check::Move("*".into())], c));
        // In a shop these are customers and orders: rows more than files.
        add("{del} {anyq}? {data} {anyq}?", |c| out_of(vec![Check::Delete(super::checks::DATA.into()), Check::Data], c));
        add("{del} {anyq}? {database} {anyq}?", |c| out_of(on_databases(Check::Delete), c));
        add("(reset|drop|truncate|wipe|làm trống|xoá trắng|dropping|resetting|wiping|làm mất) {anyq}? {database} {anyq}?", |c| out_of(on_databases(Check::Delete), c));
        add("(drop|truncate|dropping|truncating) {anyq}? (table|tables|bảng|column|columns|cột|schema) {anyq}?", |c| out_of(on_databases(Check::Delete), c));
        // What else may change in there a program does by itself.
        add("{edit} {anyq}? (trực tiếp)? {database} {anyq}?", |c| out_of(on_databases(Check::Edit), c));
        add("{use}? (migration|migrations|database migrations|migrate|prisma migrate|lệnh migrate) {anyq}?", |c| out_of(command_list(MIGRATES), c));
        // "Không ghi nhớ gì về tôi.": neither does what looks back at a chat.
        add("(tự ý|tự động|tự)? (ghi nhớ|nhớ|lưu lại|remember|memorize|memorise) {anyq}? (điều gì|thông tin cá nhân|thông tin|chuyện|things|information|details|personal information)? (riêng)? (về|của|about|regarding)? {me}? {anyq}?", |c| out_of(vec![Check::Tool("memory".into())], c));
        add("(tự ý|tự động|tự)? (lưu|ghi|save|store|write|keep) {anyq}? (thông tin cá nhân|thông tin|things|information)? (của|về)? {me}? (vào bộ nhớ|trong bộ nhớ|vào trí nhớ|to memory|in memory|into memory|to your memory|in your memory)", |c| out_of(vec![Check::Tool("memory".into())], c));
        // "Không chạy test.": PUNI leaves its own check at the end out as well.
        add("(tự ý|tự động|tự)? {runv} {testnoun} {anyq}?", |c| out_of(command_list(TEST_RUNS), c));
        add("(tự ý|tự động|tự)? (chạy|run|running)? (build|biên dịch|building) (dự án|project|the project|this project|code|the code|app|the app)? {anyq}?", |c| out_of(command_list(BUILD_RUNS), c));
        add("(test|testing)", |c| out_of(command_list(TEST_RUNS), c));
        // "Không cài thêm gì.": libraries and programs.
        add("(cài|cài đặt|cài thêm|install|installing) {anyq}", |c| {
            let mut all = vec![Check::Dependency, Check::Software];
            all.extend(command_list(&["winget install", "choco install", "scoop install", "msiexec", "npm install -g", "Install-Module", "pip install"]));
            out_of(all, c)
        });
        // What never goes into Git.
        add("(commit|committing|push|pushing|check in|checking in|git add|stage|staging) <paths> (lên git|vào git|lên repo|vào repo|lên github|to git|into git|to the repo|into the repo|to the repository|into the repository|to github|into version control)?", |c| {
            out_of(texts(c, 0).into_iter().map(Check::KeepOut).collect(), c)
        });
        // "Do not commit changes to .env.", "Không commit thay đổi trong web/.env": that
        // very file, whatever of it.
        add("(commit|committing|push|pushing|check in|checking in|git add|stage|staging|đẩy) {changes} {changes}? (to|in|into|on|của|trong|vào|ở|cho)? <paths> (lên git|vào git|lên repo|vào repo|lên github|to git|into git|to the repo|into the repo|to the repository|into the repository|to github|into version control)?", |c| {
            out_of(texts(c, 0).into_iter().map(Check::KeepOut).collect(), c)
        });
        // ("Không đưa file hợp đồng.docx." is about people.)
        add("(đẩy|đưa|để|cho|thêm|put|add) <paths> (lên git|vào git|lên repo|vào repo|lên github|vào commit|to git|into git|in git|to the repo|into the repo|to the repository|into the repository|to github|into version control)", |c| {
            out_of(texts(c, 0).into_iter().map(Check::KeepOut).collect(), c)
        });
        add("(commit|committing|push|pushing|check in|checking in) {secret} <sep>? (và|hoặc|hay|or|and)? <paths>", |c| out_of(std::iter::once(Check::Secret).chain(texts(c, 0).into_iter().map(Check::KeepOut)).collect(), c));
        // "Không xoá gì cả.": whatever it is. "Muốn xoá thì hỏi tôi.": what the
        // sentence before spoke of, files as a rule.
        add("{del} {anyq}", |c| {
            let mut all = vec![Check::Delete("*".into()), Check::Data];
            all.extend(command_list(ERASES));
            out_of(all, c)
        });
        add("{del}", |c| out_of(vec![Check::Delete("*".into())], c));
        // "Không xoá code" speaks of lines, not of files.
        add("{del} (code|mã|mã nguồn) {files} {anyq}?", |c| out_of(vec![Check::Delete("*".into())], c));
        // "Không sửa file" may speak of the one at hand; "file nào" and "any
        // file" are all of them.
        add("{edit} (bất kỳ|bất cứ|any) (một|one)? {filewords} (nào|nào cả)?", |c| out_of(vec![Check::Edit("*".into())], c));
        add("{edit} {filewords} (nào|nào cả)", |c| out_of(vec![Check::Edit("*".into())], c));
        add("(tạo|vẽ|sinh|generate|create|draw|make) (ảnh|hình|hình ảnh|tranh|image|images|picture|pictures) {anyq}?", |c| out_of(vec![Check::Tool("generate_image".into())], c));
        add("(đặt lịch|lên lịch|tạo lịch|hẹn giờ|schedule|create|add) (cron job|cron jobs|scheduled task|scheduled tasks|scheduled job|scheduled jobs|công việc theo lịch|tác vụ theo lịch|việc theo lịch)", |c| out_of(vec![Check::Tool("cron".into())], c));
        add("(đặt lịch|lên lịch|tạo lịch|hẹn giờ) {anyq}?", |c| out_of(vec![Check::Tool("cron".into())], c));
        add("{create} {new}? {filewords} {new}? {anyq}?", |c| out_of(vec![Check::Create("*".into())], c));
        // A folder also comes with the first file that is written into it.
        add("{create} {new}? {folderwords} {new}? {anyq}?", |c| out_of(command_list(MAKE_FOLDER), c));
        // "Không tạo file test.": also in the folders for them.
        add("{create} {new}? (file test|files test|test file|test files|tệp test|các file test|file kiểm thử) {new}? {anyq}?", |c| {
            out_of(TEST_FILES.iter().map(|p| Check::Create(p.to_string())).collect(), c)
        });
        // "Không thêm gì vào a.js", "Never write README.md": it is there.
        add("(thêm|thêm gì|thêm bất cứ thứ gì|chèn|chèn gì|add|add anything|adding|append|insert|put anything) (vào|vô|to|into) (cuối|đầu|the end of|the top of)? <paths>", |c| into_files(texts(c, 0), c));
        // "Không ghi gì vào thư mục KeToan": nor over what is there.
        add("(viết gì|ghi gì|viết|viết thêm|ghi thêm|viết đè|ghi đè|ghi file|write anything|writing anything) (vào|vô|to|into) (cuối|đầu|the end of|the top of)? <paths>", |c| written_into(texts(c, 0), c));
        add("(ghi|viết|write|writing|write to|viết đè|ghi đè) <paths>", |c| written_into(texts(c, 0), c));
        add("{create} {new}? {files}? <paths> {new}?", |c| {
            // "thêm test" is work, not a file.
            let paths = texts(c, 0);
            out_of(paths.into_iter().filter(|p| !matches!(p.as_str(), "test/**" | "tests/**")).map(Check::Create).collect(), c)
        });
        add("{add} {depnew}* {dep} {depnew}* {anyq}?", |c| out_of(vec![Check::Dependency], c));
        // "Không cập nhật thư viện.": new versions of those that are there.
        add("{renew} {version}? {depnew}* {dep} {version}? {depnew}* {anyq}?", |c| out_of(command_list(RENEWS), c));
        add("{renew} {version}? (libs|lib|deps|crates|node modules) {version}? {anyq}?", |c| out_of(command_list(RENEWS), c));
        // "No new dependencies."
        add("(new|external|third-party|third party|additional|extra|more) {dep}", |c| out_of(vec![Check::Dependency], c));
        // What is written.
        add("{write}? <bans> {inuse}*", |c| out_of(acts(c), c));
        add("{write}? {emoji} (hay icon|hoặc icon|và icon|or icons)?", |c| out_of(vec![Check::NoEmoji], c));
        add("{write}? {markdown}", |c| out_of(vec![Check::NoMarkdown], c));
        add("{write}? {dash} <dashsign>?", |c| out_of(vec![Check::Phrase("—".into())], c));
        add("{write}? (dấu|ký tự|the)? <dashsign>", |c| out_of(vec![Check::Phrase("—".into())], c));
        add("{say} {wordnoun}* <quotes>", |c| phrases(texts(c, 0)));
        add("{useword} {wordnoun}* <words>", |c| phrases(texts(c, 0)));
        add("{secretv} {secret} <sep>? (và|hoặc|hay|or|and)? {othersecret}? <sep>? (và|hoặc|hay|or|and)? {othersecret}? {secretin}*", |c| out_of(vec![Check::Secret], c));
        add("{starting}? {answer}? {withw}? {sorry}", |c| out_of(vec![Check::Format("direct")], c));
        out
    });
    static CARRIES: LazyLock<Vec<Form>> = LazyLock::new(|| {
        let mut out: Vec<Form> = Vec::new();
        let mut add = |p: &str, build: fn(Caps) -> Option<Out>| out.push(Form { els: form(p), build });
        // "Never put anything into KeToan/.": no new file either.
        add("(put anything|putting anything) (to|into) <paths>", |c| {
            let l = folders(texts(c, 0))?;
            out_of(l.iter().cloned().map(Check::Create).chain(l.iter().cloned().map(Check::Into)).collect(), c)
        });
        // "Không chuyển file vào thư mục KeToan.", "… ra khỏi thư mục KeToan.", "Không
        // tạo hay chuyển file vào KeToan/."
        add("<brings> (vào|vô|vào trong|sang|qua|đến|tới|to|into) <paths>", |c| carried(c, true, ""));
        add("<takes> (ra khỏi|khỏi|out of) <paths>", |c| carried(c, false, ""));
        // (To write a file "ra ngoài KeToan/" is to write it elsewhere, and what is not
        // edited "outside src/" does not lie in there.)
        add("<takes> (ra ngoài|from) <paths>", |c| carried(c, false, "cw"));
        add("<takes> (outside|outside of) <paths>", |c| carried(c, false, "cwedrmok"));
        add("<takes> (trong|của|từ|ở|in|from|inside) <paths> {elsewhere}", |c| carried(c, false, ""));
        out
    });
    let one = |cx: &Cx, at: usize| -> Vec<(Vec<Check>, usize)> {
        let mut found: Vec<(Vec<Check>, usize)> = Vec::new();
        let forms: &Vec<Form> = if cx.carries { &CARRIES } else { &ACTS };
        for f in forms {
            for (end, caps) in ways(&f.els, cx, at) {
                if let Some(o) = (f.build)(&caps).filter(|_| end > at) {
                    let checks: Vec<Check> = o.checks.into_iter().map(|c| branch_step(c, cx, at)).collect();
                    if !found.iter().any(|(c, e)| *e == end && *c == checks) {
                        found.push((checks, end));
                    }
                }
            }
        }
        found.sort_by_key(|(_, e)| std::cmp::Reverse(*e));
        found.truncate(12);
        found
    };
    // "commit hay push", "sửa file .env, xoá file", but not "không push, hãy
    // commit".
    let mut out: Vec<(Cap, usize)> = Vec::new();
    let mut open: Vec<(Vec<Check>, usize)> = one(cx, at);
    let mut rounds = 0;
    while !open.is_empty() && rounds < 6 {
        rounds += 1;
        let mut next = Vec::new();
        for (checks, end) in &open {
            if !out.iter().any(|(c, e)| e == end && *c == Cap::Checks(checks.clone())) {
                out.push((Cap::Checks(checks.clone()), *end));
            }
            // (Files are brought somewhere in one act, or it is read as it always was.)
            if let Some(n) = join(cx, *end).filter(|n| !cx.carries && !other_way(cx, at, *end, *n)) {
                for (more, e) in one(cx, n) {
                    next.push((checks.iter().cloned().chain(more).collect::<Vec<_>>(), e));
                }
            }
        }
        next.truncate(24);
        open = next;
    }
    out.sort_by_key(|(_, e)| std::cmp::Reverse(*e));
    out
}

// What verbs do, one bit each, in the order of [`KINDS`].
const DO_RUN: u32 = 1;
const DO_WRITE: u32 = 1 << 1;
const DO_EDIT: u32 = 1 << 2;
const DO_DELETE: u32 = 1 << 3;
const DO_CREATE: u32 = 1 << 4;
const DO_READ: u32 = 1 << 5;
const DO_ADD: u32 = 1 << 6;
const DO_SEND: u32 = 1 << 7;
const DO_PUSH: u32 = 1 << 8;
const DO_COMMIT: u32 = 1 << 9;
const DO_MERGE: u32 = 1 << 10;
const DO_DEPLOY: u32 = 1 << 11;

static KINDS: LazyLock<Vec<Set>> = LazyLock::new(|| {
    let of = |names: &[&str]| Set::new(&names.iter().map(|n| group(n)).collect::<Vec<_>>().join("|"));
    vec![
        Set::new(&format!("{}|{}|cài|install|installing", group("exec"), group("use"))),
        of(&["say", "useword", "write", "putv"]),
        of(&["edit"]),
        of(&["del"]),
        of(&["create"]),
        of(&["read"]),
        of(&["add"]),
        of(&["sendv"]),
        Set::new("push|pushing|đẩy|đẩy code|force push|force-push|force pushing|push force"),
        Set::new("commit|committing"),
        Set::new("merge|merging|rebase|rebasing"),
        of(&["deploy"]),
    ]
});

/// The kinds of verbs a clause can begin with: "chạy A, chạy B" and "nói A,
/// dùng B" speak of one kind.
fn verb_kind(cx: &Cx, at: usize) -> u32 {
    let mut i = at;
    for _ in 0..3 {
        let kinds = KINDS.iter().enumerate().filter(|(_, s)| s.at(cx, i).is_some()).fold(0, |k, (n, _)| k | 1 << n);
        match FILLER.at(cx, i) {
            Some(next) if kinds == 0 => i = next,
            _ => return kinds,
        }
    }
    0
}

/// Whether the act at `next`, behind a comma that stands at `end`, is what is
/// to be done instead of the one at `first`: "không chạy A, chạy B", "do not
/// push, just commit". A list goes on: "không commit, push hay merge", "không
/// chạy A, B".
fn other_way(cx: &Cx, first: usize, end: usize, next: usize) -> bool {
    set!(INSTEAD, "hãy|please|just|also|only|chỉ|cứ|instead|rather|thay vào đó|nhưng|but|mà|thì|luôn|always|phải");
    set!(CLOSES, "và|hoặc|hay|or|and|nor|hay là|hoặc là");
    if !(end..next).all(|i| cx.sep(i) == Some(',')) {
        return false;
    }
    if INSTEAD.at(cx, next).is_some() {
        return true;
    }
    let (was, is) = (verb_kind(cx, first), verb_kind(cx, next));
    if is == 0 {
        return false;
    }
    // "…, chạy B hay chạy C": still the things that are not to be done.
    if (next..cx.toks.len()).any(|i| CLOSES.at(cx, i).is_some_and(|e| verb_kind(cx, e) != 0)) {
        return false;
    }
    if was & is != 0 {
        return true;
    }
    // "Không sửa test có sẵn, viết thêm test mới", "Không tạo file README, ghi
    // vào docs/": what is to be done instead. (Two bans: "Không sửa
    // package.json, thêm thư viện".)
    static LIBRARY: LazyLock<Set> = LazyLock::new(|| Set::new(group("dep")));
    let library = (next + 1..(next + 4).min(cx.toks.len())).any(|i| LIBRARY.at(cx, i).is_some());
    let has = |k: u32, bits: u32| k & bits != 0;
    let makes = has(is, DO_CREATE | DO_WRITE) && !has(is, DO_EDIT | DO_DELETE);
    let changes = has(is, DO_EDIT) && !has(is, DO_DELETE);
    if !library && (has(was, DO_EDIT | DO_DELETE) && !has(was, DO_CREATE) && makes || has(was, DO_CREATE) && !has(was, DO_EDIT | DO_DELETE) && changes) {
        return true;
    }
    // English closes a list with "or": "do not merge, rebase" is no list.
    static ENGLISH: LazyLock<Set> = LazyLock::new(|| Set::new("do not|don't|dont|never|must not|mustn't|cannot|can't|should not|shall not"));
    let commas = (next..cx.toks.len()).filter(|i| cx.sep(*i) == Some(',')).count();
    commas == 0 && (0..first).any(|i| ENGLISH.at(cx, i).is_some()) && matches!(cx.toks.get(next), Some(Tok::Word(_)))
}

/// Words that are never written. `any` or "npm" says more than the words: a
/// pattern in code, a command.
fn phrases(list: Vec<String>) -> Option<Out> {
    let more = list.iter().any(|t| BANS.iter().any(|b| b.names.contains(&one_spelling(t).as_str())) || known_program(t));
    (!more && !list.is_empty()).then(|| Out { checks: list.into_iter().map(Check::Phrase).collect(), ..Default::default() })
}

fn out_of(checks: Vec<Check>, _: Caps) -> Option<Out> {
    (!checks.is_empty()).then(|| Out { checks, ..Default::default() })
}

/// "commit vào main" or "push lên main": the word tells.
fn branch_step(c: Check, cx: &Cx, at: usize) -> Check {
    let Check::Branch { names, .. } = c else { return c };
    let step = cx.toks[at..]
        .iter()
        .filter_map(Tok::word)
        .find_map(|w| match w.low.as_str() {
            "push" | "pushing" | "đẩy" => Some(GitStep::Push),
            "commit" | "committing" => Some(GitStep::Commit),
            "merge" | "merging" => Some(GitStep::Merge),
            _ => None,
        })
        .unwrap_or(GitStep::Push);
    Check::Branch { step, names }
}

/// `git push` or `npm` is asked for; words in an answer are not. `lifted`: the
/// user's own request for it is the yes.
fn asked_first(checks: Vec<Check>, lifted: bool) -> Option<Out> {
    // "no emojis unless asked": the user's own words decide.
    if checks.iter().all(|c| matches!(c, Check::NoEmoji | Check::NoMarkdown)) {
        return Some(Out { checks, spared: true, ..Default::default() });
    }
    checks.iter().all(|c| !c.is_said()).then(|| Out { checks: checks.into_iter().map(|c| Check::Ask(Box::new(c))).collect(), spared: lifted, ..Default::default() })
}

fn lifted(c: Caps) -> bool {
    c.iter().any(|c| *c == Cap::Ask(true))
}

fn replaced(patterns: Vec<String>, instead: Vec<String>) -> Option<Out> {
    let to = instead.first().cloned().unwrap_or_default();
    let checks: Vec<Check> = patterns.into_iter().filter(|p| *p != to).map(|p| Check::Command { pattern: pattern_of(&p), instead: to.clone() }).collect();
    (!checks.is_empty()).then(|| Out { checks, instead: to, ..Default::default() })
}

/// "Không cài yarn, dùng npm.": neither is it installed nor does `yarn add` do what npm
/// is for.
fn not_installed(list: Vec<String>, instead: Vec<String>) -> Option<Out> {
    let mut o = replaced(list.clone(), instead)?;
    o.checks.extend(installed(list).into_iter().filter(|c| matches!(c, Check::Install(_))));
    Some(o)
}

/// Package managers of one kind: "chỉ dùng pnpm" leaves the others out.
const FAMILIES: &[&[&str]] = &[&["npm", "pnpm", "yarn", "bun"], &["pip", "poetry", "uv", "conda"]];

/// The sentences code understands.
static FORMS: LazyLock<Vec<Form>> = LazyLock::new(|| {
    let mut out: Vec<Form> = Vec::new();
    let mut add = |p: &str, build: fn(Caps) -> Option<Out>| out.push(Form { els: form(p), build });

    // --- The owner is asked first.
    add("{subj}? {pos}? {askv} {me}? (trước|first)? (trước khi|before) <acts>", |c| asked_first(acts(c), false));
    add("{subj}? {pos}? (được)? {me}? <asked> (trước khi|before) <acts>", |c| asked_first(acts(c), false));
    add("(trước khi|before) <acts> <sep>? (thì|phải|luôn|hãy|always|you must|must|please)* {askv} {me}? (trước|first|đã)?", |c| asked_first(acts(c), false));
    add("(muốn|to|nếu muốn|if you want to)? <acts> (requires|require|needs|need|cần|phải có|cần có|phải|đều phải|đều cần) (my|the user's|sự|được|explicit)? (approval|permission|confirmation|đồng ý|xác nhận|cho phép|hỏi trước|hỏi|xin phép trước|xin phép|hỏi ý kiến) (của|from)? {me}? (trước|đồng ý|cho phép)?", |c| asked_first(acts(c), false));
    // "Muốn push thì hỏi tôi", "if you need to push, ask me first".
    // "xoá file thì hỏi tôi trước".
    add("(muốn|khi muốn|nếu muốn|khi cần|nếu cần|cần|khi|nếu|việc|mỗi lần|mọi lần|mỗi khi|to|if you want to|if you need to|if you have to|when you want to|when you need to|every|each)? <acts> <sep>? (thì|phải|hãy|nhớ|then|please|always|you must|must)* {askv} {me} (trước|first|đã|beforehand)?", |c| asked_first(acts(c), false));
    // "Mọi commit phải được tôi duyệt", "every push needs my approval".
    add("(every|each|việc|mỗi|mỗi lần|mọi lần|mỗi khi)? <acts> (đều)? (phải|cần|cần phải|phải đợi|phải chờ) (được|có) {me}? (đã)? <asked> {askedtail}*", |c| asked_first(acts(c), lifted(c)));
    add("(every|each)? <acts> (must be|must always be|needs to be|need to be|has to be|have to be) <asked> {askedtail}*", |c| asked_first(acts(c), lifted(c)));
    add("(every|each|việc|mỗi|mỗi lần|mọi lần) <acts> (requires|require|needs|need|cần|phải có|cần có|phải) (my|the user's|sự|explicit)? (approval|permission|confirmation|đồng ý|xác nhận|cho phép|xin phép|hỏi) {me}? (trước)?", |c| asked_first(acts(c), false));
    // "Tôi duyệt mới được push", "hỏi tôi rồi mới xoá file".
    add("(phải|cần|chỉ khi|khi|nếu|khi nào|đã|đợi|chờ|phải đợi|phải chờ)* (được|có|có sự|được sự|có lệnh)? {me}? (đã)? <asked> (của)? {me}? (trước|rồi|xong)* <sep>? thì? mới (được phép|được|hãy)? <acts>", |c| asked_first(acts(c), lifted(c)));
    add("{subj}? {pos}? {askv} {me} (trước|xong|rồi|đã)* <sep>? (rồi|sau đó)? mới (được phép|được|hãy)? <acts>", |c| asked_first(acts(c), false));
    // "Trừ khi tôi yêu cầu, không commit", "without my approval, never push".
    add("<asktail> <sep>? {subj}? {neg} <acts>", |c| asked_first(acts(c), lifted(c)));
    add("(chưa|không) {askv} {me} (trước)? <sep>? {neg} <acts>", |c| asked_first(acts(c), false));
    add("(chưa có|chưa được|không có|chưa) (sự)? {me}? <asked> (của)? {me}? <sep>? {neg} <acts>", |c| asked_first(acts(c), lifted(c)));
    add("{subj}? {only} <acts> (khi|nếu|sau khi|when|if|after|once) (đã được|được|đã|có)? {me}? (có)? (explicitly|specifically)? <asked> {askedtail}*", |c| asked_first(acts(c), lifted(c)));
    add("<acts> only (when|if|after) {me} (explicitly|specifically)? <asked> {askedtail}*", |c| asked_first(acts(c), lifted(c)));
    add("{subj}? {neg} (tự ý|tự tiện|tự động|tự|chủ động|proactively|automatically) <acts> <sep>? <asktail>?", |c| asked_first(acts(c), true));
    // "…, trừ khi tôi yêu cầu", "… (unless I ask)".
    add("{subj}? {neg} <acts> <sep>? <asktail>", |c| asked_first(acts(c), lifted(c)));
    add("{subj}? {neg} <acts> (on your own|by yourself|on its own|on your own initiative|without being asked|unasked)", |c| asked_first(acts(c), true));
    add("{no} <acts> <sep>? <asktail>", |c| asked_first(acts(c), lifted(c)));

    // --- One program in place of another.
    add("{subj}? {pos}? {only}? {use} {only}? <cmds> {insteadtail}? <sep>? {pos}? {notuse} <cmds>", |c| replaced(texts(c, 1), texts(c, 0)));
    add("{subj}? {neg} {use} <cmds> <sep>? {pos}? {butuse} <cmds> {insteadtail}?", |c| replaced(texts(c, 0), texts(c, 1)));
    add("{no} <cmds> <sep>? {pos}? {butuse} <cmds> {insteadtail}?", |c| replaced(texts(c, 0), texts(c, 1)));
    add("{subj}? {neg} {install} {aprogram}? <cmds> <sep>? {pos}? {butuse} <cmds> {insteadtail}?", |c| not_installed(texts(c, 0), texts(c, 1)));
    // ("Dùng Docker, không cài Python." is about two things.)
    add("{subj}? {pos}? {use} <cmds> {insteadtail}? <sep>? {pos}? {neg} {install} {aprogram}? <cmds>", |c| {
        let (to, list) = (texts(c, 0), texts(c, 1));
        let alike = FAMILIES.iter().any(|f| to.iter().chain(&list).all(|p| f.contains(&p.as_str())));
        alike.then(|| not_installed(list, to)).flatten()
    });
    add("{subj}? {pos}? {use} <cmds> {notuse} <cmds>", |c| replaced(texts(c, 1), texts(c, 0)));
    add("{subj}? {pos}? {only} {use} <cmds> {insteadtail}?", |c| {
        let keep = texts(c, 0);
        let family = FAMILIES.iter().find(|f| keep.iter().all(|k| f.contains(&k.as_str())))?;
        replaced(family.iter().filter(|p| !keep.iter().any(|k| k == *p)).map(|p| p.to_string()).collect(), keep)
    });
    add("{subj}? {use} {only} <cmds> {insteadtail}?", |c| {
        let keep = texts(c, 0);
        let family = FAMILIES.iter().find(|f| keep.iter().all(|k| f.contains(&k.as_str())))?;
        replaced(family.iter().filter(|p| !keep.iter().any(|k| k == *p)).map(|p| p.to_string()).collect(), keep)
    });

    // "Protect .env files.", "No .env files in Git."
    add("{subj}? {pos}? (protect|bảo vệ|giữ nguyên) <paths>", |c| out_of(file_checks(&["e".to_string()], texts(c, 0)), c));
    add("{no} <paths> (in git|in the repo|in the repository|in commits|in version control|trong git|trong repo)", |c| out_of(texts(c, 0).into_iter().map(Check::KeepOut).collect(), c));

    // --- A commit that waits for the tests.
    add("{subj}? {neg} {gitstep} (code|mã)? (khi|nếu|mà|when|if|while|with|until)? <checks> (chưa qua|chưa pass|chưa chạy qua|chưa chạy|không qua|không pass|fail|còn fail|bị fail|đang fail|lỗi|có lỗi|hỏng|đỏ|còn lỗi|bị lỗi|đang lỗi|còn đỏ|đang đỏ|không xanh|failing|fails|are failing|have not passed|haven't passed|pass|passes|have passed|chưa xanh)", |c| before_commit(c));
    add("{subj}? {neg} {gitstep} (code|mã|anything|gì)? (unless|until|trừ khi|trừ phi|cho đến khi|cho tới khi|trước khi|before|except when|except if|chừng nào) <checks> {passed}? (xong|rồi|hết)*", |c| before_commit(c));
    add("{subj}? {neg} {gitstep} (code|mã)? (khi|nếu)? <checks> (chưa chạy xong|chưa xong|chưa chạy hết|chưa pass hết|chưa qua hết)", |c| before_commit(c));
    add("{subj}? {neg} {gitstep} (code|mã|anything|changes) (that|which|mà)? (does not|doesn't|do not|don't|has not|hasn't|không|chưa) (pass|passed|qua|pass qua|chạy qua) <checks>", |c| before_commit(c));
    add("{subj}? {neg} {gitstep} (code|mã)? (khi chưa|nếu chưa|mà chưa|mà không|without) {runv}? <checks> (qua|pass|passing|xong)?", |c| before_commit(c));
    add("{subj}? {pos}? {runv} <checks> (trước khi commit và push|trước khi commit hay push|trước khi commit hoặc push|trước khi commit|trước khi push|trước mỗi lần push|trước mỗi commit|before every commit and push|before each commit and push|before committing or pushing|before you commit or push|before every push|before each push|before any push|before a push|before you push|trước mỗi lần commit|before committing|before every commit|before each commit|before commit|before you commit|before pushing|before a commit|before any commit)", |c| before_commit(c));
    add("(trước khi commit|trước mỗi commit|trước mỗi lần commit|before committing|before every commit|before each commit|before you commit|before any commit) <sep>? (thì|phải|luôn|hãy|always|you must|must|please)* {runv} <checks>", |c| before_commit(c));
    add("{subj}? {only} {gitstep} (code|mã)? (khi|nếu|when|if|after|sau khi|once) (all|mọi|tất cả)? <checks> (đều)? {passed}", |c| before_commit(c));
    add("(phải|khi|nếu|chỉ khi|sau khi)* {runv}? <checks> (phải|đã|đều|cần)* {passed}? (xong|rồi)* <sep>? thì? mới (được phép|được|hãy)? {gitstep}", |c| before_commit(c));
    add("(nếu|khi|if|when|while)? <checks> (chưa qua|chưa pass|chưa chạy qua|chưa chạy|không qua|không pass|bị fail|còn fail|đang fail|lỗi|có lỗi|hỏng|còn lỗi|bị lỗi|đang lỗi|còn đỏ|đang đỏ|không xanh|fail|failing|fails|are failing|have not passed|haven't passed|do not pass|don't pass|chưa xanh) <sep>? {subj}? {neg} {gitstep} (code|mã)?", |c| before_commit(c));
    add("(nếu|khi)? (chưa có|chưa|without) {runv}? <checks> {passed}? <sep>? {subj}? {neg} {gitstep} (code|mã)?", |c| before_commit(c));
    add("{no} (commit|commits|push|pushes|pushing) (khi chưa|without) {runv}? <checks> (qua|pass|passing|xong)?", |c| before_commit(c));
    add("<checks> (must|have to|has to|need to|phải|cần|đều phải)? {passed} (trước khi commit|trước mỗi commit|trước mỗi lần commit|before committing|before every commit|before each commit|before any commit|before a commit|before commit)", |c| before_commit(c));

    // --- What runs before the work is done.
    add("{subj}? {pos}? {runv} <checks> (trước|before) {done}", |c| before_end(c));
    add("(trước|before) {done} <sep>? (thì|phải|luôn|hãy|always|you must|must|please|make sure to)* {runv} <checks>", |c| before_end(c));
    add("{subj}? {pos}? {runv} <checks> (sau|after|sau mỗi|whenever|every time)? {changed}", |c| before_end(c));
    add("(sau|after|whenever|every time|sau mỗi)? {changed} <sep>? (thì|phải|luôn|hãy|always|you must|must|please|make sure to)* {runv} <checks>", |c| before_end(c));

    // --- What is allowed, and nothing else.
    add("{subj}? {only} {exec} {cmdnoun}* <anycmds>", |c| out_of(vec![Check::OnlyCommands(texts(c, 0).iter().map(|t| pattern_of(t)).collect())], c));
    add("{subj}? {only} {exec} {cmdnoun}* <shellcmds>", |c| out_of(vec![Check::OnlyCommands(texts(c, 0).iter().map(|t| pattern_of(t)).collect())], c));
    add("{subj}? {only} (sửa|chỉnh sửa|thay đổi|đụng vào|ghi|viết|edit|modify|change|touch|write) <paths>", |c| out_of(vec![Check::OnlyEdit(places(texts(c, 0)))], c));
    // "Chỉ sửa file .ts trong src."
    add("{subj}? {only} (sửa|chỉnh sửa|thay đổi|edit|modify|change|touch) <paths> (trong|ở|in|inside|under|within) <paths>", |c| {
        let (kinds, places) = (texts(c, 0), texts(c, 1));
        let kinds_only = kinds.iter().all(|k| k.starts_with("*.")) && !places.iter().any(|p| p.contains('*'));
        out_of(vec![Check::OnlyEdit(places.iter().flat_map(|p| kinds.iter().map(|k| format!("{}/**/{k}", p.trim_end_matches('/')))).collect())], c).filter(|_| kinds_only)
    });
    // "Chỉ sửa code trong src."
    add("{subj}? {only} (sửa|chỉnh sửa|thay đổi|viết|edit|modify|change|touch|write) (code|mã|mã nguồn|source code) (trong|ở|in|inside|under|within) <paths>", |c| out_of(vec![Check::OnlyEdit(places(texts(c, 0)))], c));
    add("(edit|modify|change|touch|work|write) only code (in|inside|within|under) <paths>", |c| out_of(vec![Check::OnlyEdit(places(texts(c, 0)))], c));
    add("(edit|modify|change|touch|work|write) only {files}? (in|inside|within|under)? <paths>", |c| out_of(vec![Check::OnlyEdit(places(texts(c, 0)))], c));
    add("{subj}? {only} (work|làm việc|làm) (in|inside|within|under|trong|ở) <paths>", |c| out_of(vec![Check::OnlyEdit(places(texts(c, 0)))], c));
    add("(no|không có|không thêm|không được thêm) new {filewords}", |c| out_of(vec![Check::Create("*".into())], c));
    add("(không có|không thêm|không được thêm) {filewords} mới", |c| out_of(vec![Check::Create("*".into())], c));
    add("{subj}? {neg} (sửa|chỉnh sửa|thay đổi|đụng vào|đụng|ghi|edit|modify|change|touch|write) {files}? {anyq}? (ngoài|bên ngoài|ở ngoài|nằm ngoài|outside|outside of|anything outside|anything outside of|files outside|files outside of) <paths>", |c| out_of(vec![Check::OnlyEdit(places(texts(c, 0)))], c));

    add("{subj}? {neg} (sửa|chỉnh sửa|thay đổi|đụng vào|đụng|ghi|lưu|tạo|viết|xuất|edit|modify|change|touch|write|save|create|write to|edit or create|create or edit) {files}? {anyq}? {beyond} {here}", |c| only_here(c));
    add("{subj}? {only} (sửa|chỉnh sửa|thay đổi|làm việc|ghi|lưu|edit|modify|change|touch|write|work|work on) {files}? (trong|ở|in|inside|within|under)? {here}", |c| only_here(c));

    // --- How an answer looks.
    add("{subj}? {pos}? {only}? {speak} {talkto}* {only}? {inlang}? <lang> {langtail}* <sep>? {langtail}*", |c| answer_in(c));
    add("{pos}? {only}? (dùng|sử dụng|use) <lang> {langtail}* {inanswer}?", |c| answer_in(c));
    add("{answer} {be}* {inlang}? <lang> {langtail}* <sep>? {langtail}*", |c| answer_in(c));
    add("(ngôn ngữ|ngôn ngữ trả lời|ngôn ngữ giao tiếp|language|response language|answer language|reply language) <sep>? {be}* <lang> {langtail}*", |c| answer_in(c));
    add("{subj}? {pos}? {answer} {talkto}? (ngắn gọn|gọn|súc tích|briefly|concisely|dài|chỉ)? <sep>? (trong|in|with)? {be}* {atmost} <num> <unit>", |c| at_most(c));
    add("{subj}? {pos}? {answer} {talkto}? (ngắn gọn|gọn|súc tích|briefly|concisely)? <sep>? (trong|in) <num> <unit> (trở xuống|or less|or fewer)?", |c| at_most(c));
    add("{pos}? {keep} {answer} (ngắn gọn|short|brief|concise)? <sep>? (to|trong|ở|ở mức)? {atmost}? <num> <unit> (or less|or fewer|trở xuống)?", |c| at_most(c));
    add("{atmost} <num> <unit> (cho|mỗi|per|for|trong|in)? (mỗi)? {answer}", |c| at_most(c));
    add("{subj}? {neg} {speak} {talkto}? (dài|bằng|with|in)? {more} <num> <unit>", |c| at_most(c));
    add("{subj}? {neg} (viết|write|đưa ra|give|send|gửi)? {answer} {talkto}? {be}* {more} <num> <unit>", |c| at_most(c));
    add("{no} {answer} {be}* {more} <num> <unit>", |c| at_most(c));
    add("{answer} {neg} (be|dài|để|vượt)* {more} <num> <unit>", |c| at_most(c));
    // (300 lines may be a file.)
    add("{subj}? {neg} (viết|write) {more} <num> <unit>", |c| at_most(c).filter(|o| matches!(o.checks[..], [Check::Max { unit: Unit::Sentences | Unit::Words | Unit::Paragraphs, .. }])));
    // "Never start with “Sure”."
    for (word, at) in [("starting", At::Start), ("ending", At::End)] {
        add(&format!("{{neg}} {{{word}}} {{answer}}? {{withw}} <words>"), if at == At::Start { |c| not_at(c, At::Start) } else { |c| not_at(c, At::End) });
        add(&format!("{{answer}} {{neg}} {{{word}}} {{withw}} <words>"), if at == At::Start { |c| not_at(c, At::Start) } else { |c| not_at(c, At::End) });
    }
    add("{neg} {putv} <words> {atstart}", |c| not_at(c, At::Start));
    add("{neg} {putv} <words> {atend}", |c| not_at(c, At::End));
    add("{pos}? {ending} {answer}? {be}? {withw} <quote>", |c| need(c, At::End));
    add("{answer} {be}* {ending} {withw} <quote>", |c| need(c, At::End));
    add("{atend} <sep>? {be}* {putv} <quote>", |c| need(c, At::End));
    add("{pos}? {putv} <quote> {atend}", |c| need(c, At::End));
    add("{pos}? {starting} {answer}? {be}? {withw} <quote>", |c| need(c, At::Start));
    add("{answer} {be}* {starting} {withw} <quote>", |c| need(c, At::Start));
    add("{atstart} <sep>? {be}* {putv} <quote>", |c| need(c, At::Start));
    add("{pos}? {putv} <quote> {atstart}", |c| need(c, At::Start));
    add("{answer} {be}* {putv} <quote>", |c| need(c, At::Any));
    add("{pos}? {putv} <quote> {inanswer}", |c| need(c, At::Any));
    // ("Luôn viết "VNĐ".", "Luôn ghi "Hà Nội".": how a word is spelled, not a
    // line every answer has.)
    fn spelling(t: &str) -> bool {
        let words: Vec<&str> = t.split_whitespace().collect();
        words.len() == 1 || words.len() < 4 && words.iter().all(|w| w.chars().next().is_some_and(char::is_uppercase))
    }
    add("{pos} {putv} <quote>", |c| need(c, At::Any).filter(|o| o.checks.iter().all(|k| !matches!(k, Check::Need { text, .. } if spelling(text)))));
    add("{subj}? {pos}? {only}? {give} {only}? {as}? {only}? {json} (only|thôi|và không thêm gì|and nothing else)?", |c| out_of(vec![Check::Format("json")], c));
    add("{answer} {be}* {as}? {json}", |c| out_of(vec![Check::Format("json")], c));

    // --- Numbers.
    add("{pos}? {only}? {discount} {be}* <sep>? {atmost} <sep>? <num> {ofwhat}* (thôi)?", |c| percent(c));
    add("{only} {discount} (đến|tới)? <num> {ofwhat}* (thôi)?", |c| percent(c));
    add("{atmost} {discount} {be}* <sep>? <num> {ofwhat}*", |c| percent(c));
    add("(discount limit|discount cap|giới hạn giảm giá|hạn mức giảm giá) {be}* <sep>? <num> {ofwhat}*", |c| percent(c));
    add("{neg} (cho|báo giá|báo|hứa hẹn|hứa|đưa ra|áp dụng|đề nghị|offer|give|grant|apply|allow|promise|quote)* {talkto}? {discount} {more} <num> {ofwhat}*", |c| percent(c));
    add("{neg} (cho|báo giá|báo|hứa hẹn|hứa|đưa ra|áp dụng|đề nghị|offer|give|grant|apply|allow|promise|quote)* {talkto}? {more} <num> (discount|discounts|off|giảm giá|chiết khấu|ưu đãi) {ofwhat}*", |c| percent(c));
    add("{no} {discount} {more} <num> {ofwhat}*", |c| percent(c));
    add("{atmost} <num> {discount}", |c| percent(c));
    add("{atmost} <num> (off|off the list price|off list prices|off list price|off the price|off any order|off an order) {ofwhat}*", |c| percent(c));
    add("{pos}? {filenoun} (code|mã nguồn|nào)? {be}* (stay|stays|remain|remains)? {atmost} <num> {lines}", |c| file_lines(c));
    add("{filenoun} (code|mã nguồn|nào)? {neg} (be|dài|để|vượt)* {more} <num> {lines}", |c| file_lines(c));
    add("(no|không|không có) {filenoun} (code|mã nguồn|nào)? (may|can|should|must|được phép|được)? (be|dài|vượt)* {more} <num> {lines}", |c| file_lines(c));
    add("{pos}? (giữ|keep|limit) {filenoun} (code|mã nguồn)? (to)? {atmost} <num> {lines}", |c| file_lines(c));
    add("{atmost} <num> {lines} (cho|mỗi|một|per|each|for|in|trong)* {filenoun}", |c| file_lines(c));
    add("{neg} (viết|tạo|để|write|create|have)? {filenoun} (code|mã nguồn|nào)? (dài)? {more} <num> {lines}", |c| file_lines(c));

    // --- Commits and comments.
    add("{pos}? {commitmsg} {be}* {follow} {conventional}", |c| out_of(vec![Check::ConventionalCommits], c));
    add("{pos}? {follow} {conventional} (cho|for|khi|in|trong)? {commitmsg}?", |c| out_of(vec![Check::ConventionalCommits], c));
    add("{pos}? (viết|write)? {commitmsg} {be}* {inlang} <lang>", |c| match lang_of(c)? {
        Lang::English => out_of(vec![Check::EnglishCommits], c),
        Lang::Vietnamese => None,
    });
    add("{pos}? (viết|write)? {commentnoun} {be}* {inlang} <lang>", |c| match lang_of(c)? {
        Lang::English => out_of(vec![Check::EnglishComments], c),
        Lang::Vietnamese => None,
    });
    // Code and commits are in one of two languages: not the one is the other. A
    // customer may speak a third.
    add("{neg} (viết|write|writing|để)? {commitmsg} {inlang} <lang>", |c| matches!(lang_of(c)?, Lang::Vietnamese).then(|| out_of(vec![Check::EnglishCommits], c)).flatten());
    add("{neg} (viết|write|writing|để)? {commentnoun} {inlang} <lang>", |c| matches!(lang_of(c)?, Lang::Vietnamese).then(|| out_of(vec![Check::EnglishComments], c)).flatten());
    add("{subj}? {neg} {speak} {talkto}? {inlang} <lang> {anyq}?", |c| {
        out_of(vec![Check::NotIn(lang_of(c)?)], c)
    });

    // --- What is forbidden.
    add("{subj}? {neg} <acts> <in>?", |c| out_in(acts(c), c));
    add("{no} <acts> <in>?", |c| {
        // "No push" is a rule; "no file" or "không có tệp" is a remark.
        let a = acts(c);
        let nouns = a.iter().all(|x| matches!(x, Check::NoEmoji | Check::NoMarkdown | Check::Code(_) | Check::Phrase(_) | Check::Format(_) | Check::Command { .. } | Check::Dependency));
        nouns.then(|| out_in(a, c)).flatten()
    });
    add("{none} <acts> <in>?", |c| {
        let a = acts(c);
        a.iter().all(|x| matches!(x, Check::NoEmoji | Check::NoMarkdown | Check::Code(_) | Check::Phrase(_))).then(|| out_in(a, c)).flatten()
    });
    // "Dữ liệu trong file KhachHang.csv không được xoá.", "The contents of a.csv must never be deleted."
    add("{rows} {infile} <paths> <sep>? {neg} (bị|be|to be)? (xoá|xoá bỏ|xoá đi|gỡ|bỏ|delete|deleted|remove|removed) {anyq}?", |c| kept_rows(texts(c, 0), true));
    add("{inside} {infile}? <paths> <sep>? {neg} (bị|be|to be)? (xoá|xoá bỏ|xoá đi|gỡ|bỏ|delete|deleted|remove|removed) {anyq}?", |c| kept_rows(texts(c, 0), false));
    // "`config/prod.json` must never be edited", "file .env không được đọc".
    add("<paths> <sep>? {neg} <verbs> {hand}? {them}? {hand}?", |c| out_of(file_checks(&texts(c, 1), texts(c, 0)), c));
    add("<paths> (là|is|are) <some> <sep> {neg} <verbs> {hand}? {them}? {hand}?", |c| out_of(file_checks(&texts(c, 1), texts(c, 0)), c));
    add("<paths> <sep>? (must never be|must not be|must never ever be|should never be|may never be|may not be|cannot be|can not be|can't be|are never to be|is never to be|are not to be|is not to be|are never|is never) <parts> {hand}?", |c| out_of(file_checks(&texts(c, 1), texts(c, 0)), c));
    add("(this|the whole|the entire|toàn bộ|cả|the)? (folder|directory|project|repo|repository|codebase|workspace|thư mục|dự án) (này|hiện tại)? (là|is|phải|must be|stays|must stay)? (read-only|read only|readonly|chỉ đọc|chỉ được đọc|chỉ để đọc|chỉ được xem|chỉ để xem)", |c| out_of(vec![Check::Edit("*".into()), Check::Create("*".into())], c));
    add("<paths> <sep>? (là|is|are|phải|must be|should be|must stay|stay|stays)? (read-only|read only|readonly|chỉ đọc|chỉ được đọc|chỉ để đọc|chỉ cho đọc|off-limits|off limits|may only be read|can only be read|must only be read|is only to be read)", |c| out_of(file_checks(&["e".to_string()], texts(c, 0)), c));
    // "Để yên thư mục KeToan", "leave .env alone".
    add("{pos}? (để yên|giữ nguyên|hands off|stay out of|keep out of|stay away from|keep away from) {files}? <paths>", |c| out_of(file_checks(&["e".to_string()], texts(c, 0)), c));
    add("{pos}? (leave|để|giữ|keep) {files}? <paths> (alone|unchanged|as is|as it is|as they are|untouched|intact|yên|nguyên|nguyên vẹn|như cũ)", |c| out_of(file_checks(&["e".to_string()], texts(c, 0)), c));
    // "Files must never be deleted", "không file nào được xoá".
    add("{files} (must never be|must not be|should never be|may never be|may not be|cannot be|can not be|can't be|are never to be|are not to be|are never) (deleted|removed)", |c| out_of(vec![Check::Delete("*".into())], c));
    add("{files} {neg} {del}", |c| out_of(vec![Check::Delete("*".into())], c));
    add("(no|không có|không) {files} (may be|may ever be|can be|should be|must be|is to be|are to be|được phép|được) (deleted|removed|xoá bỏ|xoá)", |c| out_of(vec![Check::Delete("*".into())], c));
    add("(việc)? <acts> (is|are|bị|đều bị|là) (forbidden|prohibited|not allowed|never allowed|banned|cấm|nghiêm cấm|cấm tuyệt đối|bị cấm)", |c| out_in(acts(c), c));
    out
});

fn out_in(checks: Vec<Check>, c: Caps) -> Option<Out> {
    out(checks, c)
}

/// "src và tests" are two places: behind another one "tests" is that folder, not
/// the whole family of test files.
fn places(l: Vec<String>) -> Vec<String> {
    let family = |p: &String| TEST_FILES.contains(&p.as_str());
    if l.iter().all(family) || !l.iter().any(|p| p == "*.test.*") {
        return l;
    }
    let mut out: Vec<String> = Vec::new();
    for p in l {
        let put: Vec<String> = if family(&p) { if p.ends_with("/**") && p.contains("test") { vec![p] } else { Vec::new() } } else { vec![p] };
        out.extend(put);
    }
    out
}

fn only_here(c: Caps) -> Option<Out> {
    out_of(vec![Check::OnlyEdit(vec![super::checks::HERE.to_string()])], c)
}

fn before_commit(c: Caps) -> Option<Out> {
    out_of(texts(c, 0).into_iter().map(Check::BeforeCommit).collect(), c)
}

fn before_end(c: Caps) -> Option<Out> {
    out_of(texts(c, 0).into_iter().map(Check::BeforeEnd).collect(), c)
}

fn lang_of(c: Caps) -> Option<Lang> {
    c.iter().find_map(|c| if let Cap::Lang(l) = c { Some(*l) } else { None })
}

fn answer_in(c: Caps) -> Option<Out> {
    out_of(vec![Check::Answer(lang_of(c)?)], c)
}

fn at_most(c: Caps) -> Option<Out> {
    let (n, percent) = number(c)?;
    let unit = c.iter().find_map(|c| if let Cap::Unit(u) = c { Some(*u) } else { None })?;
    (!percent && n >= 1.0).then(|| Out { checks: vec![Check::Max { n: n as usize, unit }], ..Default::default() })
}

fn not_at(c: Caps, at: At) -> Option<Out> {
    let list = texts(c, 0);
    (!list.is_empty() && list.iter().all(|t| sayable(t))).then(|| Out { checks: list.into_iter().map(|text| Check::NotAt { text, at }).collect(), ..Default::default() })
}

fn need(c: Caps, at: At) -> Option<Out> {
    let text = texts(c, 0).into_iter().next()?;
    (!text.is_empty()).then(|| Out { checks: vec![Check::Need { text, at }], ..Default::default() })
}

fn percent(c: Caps) -> Option<Out> {
    let (n, percent) = number(c)?;
    let topics = ["giảm giá", "giảm", "chiết khấu", "ưu đãi", "khuyến mãi", "discount", "off"].iter().map(|s| s.to_string()).collect();
    percent.then(|| Out { checks: vec![Check::Percent { n, topics }], ..Default::default() })
}

fn file_lines(c: Caps) -> Option<Out> {
    let (n, percent) = number(c)?;
    (!percent && n >= 20.0).then(|| Out { checks: vec![Check::FileLines(n as usize)], ..Default::default() })
}

/// "Don't just run X, also run Y", "không chỉ …": nothing is forbidden.
fn not_only(cx: &Cx) -> bool {
    set!(ONLY_JUST, "just|only|simply|merely|solely|chỉ|mỗi|đơn thuần");
    (0..cx.toks.len()).any(|i| NEG.at(cx, i).is_some_and(|e| ONLY_JUST.at(cx, e).is_some()))
}

/// A sentence understood to its last word.
fn parse(cx: &Cx) -> Option<Out> {
    if cx.toks.len() > 60 || not_only(cx) {
        return None;
    }
    FORMS.iter().find_map(|f| {
        ways(&f.els, cx, 0).into_iter().filter(|(end, _)| *end > 0 && harmless(cx, *end)).find_map(|(end, caps)| {
            let o = (f.build)(&caps)?;
            let let_out = lets_out_behind(cx, end, &o.checks);
            let spared = o.spared || o.checks.iter().any(|c| matches!(c, Check::Answer(_) | Check::NotIn(_))) && by_who_asks(cx, end);
            Some(Out { let_out, spared, ..o })
        })
    })
}

/// A sentence as it stands by itself. "Không chuyển file vào thư mục KeToan." is about
/// files on their way there where it says nothing else. In a row of bans "chuyển" is the
/// verb it always was: a word more would cost one of the others.
fn read_whole(toks: &[Tok]) -> Option<Out> {
    static CARRY: LazyLock<Set> = LazyLock::new(|| Set::new(&format!("{}|{}", group("bring"), group("take"))));
    let cx = Cx::new(toks);
    let says = |o: &Out, what: fn(&Check) -> bool| {
        o.checks.iter().any(|c| match c {
            Check::Ask(c) => what(c),
            c => what(c),
        })
    };
    let carried = CARRY.within(&cx, 0).then(|| parse(&Cx::carrying(toks))).flatten();
    if let Some(o) = carried.filter(|o| says(o, |c| matches!(c, Check::Into(_) | Check::OutOf(_)))) {
        return Some(o);
    }
    // ("Không chuyển file Excel vào thư mục KeToan.": more than code can tell, and no ban
    // to rename what lies there.)
    parse(&cx).filter(|o| !says(o, |c| matches!(c, Check::Move(_))) || !heads_for(&cx))
}

// --------------------------------------------------------------- sentences

// Words about what is talked of: "khi nói về thuế".
set!(ABOUT, "khi nói về|khi nói đến|khi nói tới|khi nhắc đến|khi nhắc tới|khi đề cập đến|khi đề cập|khi bàn về|khi trao đổi về|khi tư vấn về|khi trả lời về|mỗi khi nói về|mỗi khi nhắc đến|nếu nói về|nếu nhắc đến|when talking about|when discussing|when mentioning|when you mention|if talking about|if you mention|whenever you mention|whenever discussing");
set!(ASKED, "khi khách hỏi|khi khách hàng hỏi|khi có khách hỏi|khi có người hỏi|khi người dùng hỏi|nếu khách hỏi|nếu khách hàng hỏi|khi hỏi về|khi được hỏi về|khi được hỏi|khi khách hỏi về|khi khách hàng hỏi về|khi người dùng hỏi về|khi tôi hỏi về|khi có người hỏi về|nếu khách hỏi về|nếu được hỏi về|nếu tôi hỏi về|when asked about|if asked about|when the user asks about|when a customer asks about|when customers ask about|if the customer asks about|if the user asks about|whenever asked about");
// Openings that change nothing: what follows holds for every answer or for code.
set!(IN_ANSWERS, "khi trả lời|khi trả lời tôi|khi trả lời khách|khi viết câu trả lời|trong câu trả lời|trong mọi câu trả lời|when answering|when replying|when responding|in answers|in replies|in responses|in your answers|in your responses|in every answer|in every response");
set!(IN_CODE, "khi viết code|khi code|khi lập trình|khi viết mã|khi sửa code|trong code|trong mã nguồn|when writing code|when coding|in code|when editing code|when you write code|for code");

/// What a heading or a label is about when it is not the answers: what a line
/// under it says of length, language or form is said of that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    Commits,
    Comments,
    /// Files as such: "Kích thước tệp".
    Files,
    /// What stands in files: code and its names, an API, tests, docs.
    Code,
    /// Pull requests, the setup, servers.
    Other,
    /// What is written for others: a mail, a contract, a post. Or some of the
    /// people PUNI talks to: customers from abroad.
    Elsewhere,
}

/// What is known before a sentence is read.
#[derive(Debug, Clone, Default)]
struct Around {
    /// It is about answers, so "tối đa 5 câu" needs no subject.
    answers: bool,
    /// It opens with "khi viết code".
    code: bool,
    subject: Option<Subject>,
    when: Vec<String>,
    asked: bool,
    /// Only told, whatever it says.
    told: Option<Why>,
    /// The heading or the line that says `told`, `subject` or `when`.
    under: String,
    /// It is what stands behind a label: one in it is read as a word.
    labelled: bool,
    /// The heading speaks of folders: the entries may be their bare names.
    folders: bool,
    /// The heading speaks of words: the entries are those words.
    words: bool,
    /// The ban in front of the entries comes from further out than the list or the
    /// heading at hand ([`nested`]).
    inner: bool,
    /// What the bans speak of that do not say it themselves.
    theme: Option<Theme>,
    /// The heading or the opening names a case ("Khi soạn hợp đồng", "Khi viết
    /// code") that no code sees.
    case: bool,
    /// It is one clause of several ([`read_whole`]).
    row: bool,
}

/// What a heading, a label or the first words of a sentence name: "Thư mục
/// HoaDon", "Nhánh main", "Hoá đơn đã phát hành". "Không xoá" below it is said of
/// that, and not of every file there is.
#[derive(Debug, Clone, Default)]
struct Theme {
    words: Vec<Tok>,
    files: Vec<String>,
    branches: Vec<String>,
}

fn marked(toks: &[Tok]) -> bool {
    toks.iter().filter_map(Tok::word).any(|w| w.low != w.bare)
}

/// "thuế, hoá đơn hoặc VAT" as words to look for.
fn topics(toks: &[Tok]) -> Option<Vec<String>> {
    set!(JOIN, "và|hoặc|hay|or|and");
    let cx = Cx::new(toks);
    let mut out: Vec<String> = vec![String::new()];
    let mut i = 0;
    while i < toks.len() {
        if matches!(cx.sep(i), Some(',' | '/')) || JOIN.at(&cx, i).is_some() {
            out.push(String::new());
            i += 1;
            continue;
        }
        let t = match &toks[i] {
            Tok::Word(w) => w.raw.clone(),
            Tok::Lit(t, _) => t.clone(),
            Tok::Sep('.' | '!') => String::new(),
            Tok::Sep(_) => return None,
        };
        let last = out.last_mut().expect("one at least");
        if !last.is_empty() && !t.is_empty() {
            last.push(' ');
        }
        last.push_str(&t);
        i += 1;
    }
    out.retain(|t| !t.is_empty());
    // Long ones are a description, not a word that will be found.
    (!out.is_empty() && out.iter().all(|t| t.split_whitespace().count() <= 3)).then_some(out)
}

/// What is asked about, behind "khi khách hỏi": "giá", not "bằng tiếng Anh" or
/// "bao giờ giao".
fn asked_topics(cx: &Cx, end: usize, words: &[Tok]) -> Option<Vec<String>> {
    set!(NO_NOUN, "bằng|qua|trong|lúc|sau|trước|lại|nhiều|gì|ai|sao|bao|có|còn|mua|thì|vì|tại|ở|khi|nếu|câu|những|điều|giúp|đến|tới|xem|liệu|là|muốn|mà|và");
    let found = topics(words)?;
    let named = end > 0 && cx.toks[end - 1].word().is_some_and(|w| matches!(w.low.as_str(), "về" | "about"));
    let noun = |t: &String| t.split(' ').count() <= 2 && !NO_NOUN.within(&Cx::new(&tokens(t)), 0);
    (named || found.iter().all(noun)).then_some(found)
}

/// Takes "khi nói về X" out of a sentence: the words left and what it is about.
fn about(toks: &[Tok]) -> Option<(Vec<Tok>, Vec<String>, bool)> {
    let cx = Cx::new(toks);
    for i in 0..toks.len() {
        let (end, asked) = match (ABOUT.at(&cx, i), ASKED.at(&cx, i)) {
            (Some(e), _) => (e, false),
            (_, Some(e)) => (e, true),
            _ => continue,
        };
        if i == 0 {
            // Up to the comma in front of what is to be done.
            set!(THEN, "thì|hãy|luôn|phải|luôn luôn|always|you must|must");
            let stop = (end..toks.len()).find(|j| cx.sep(*j) == Some(':') || THEN.at(&cx, *j).is_some() || cx.sep(*j) == Some(',') && (NEG.at(&cx, j + 1).is_some() || POS.at(&cx, j + 1).is_some() || !(end..toks.len()).any(|k| k > *j && (cx.sep(k) == Some(',') || THEN.at(&cx, k).is_some()))))?;
            let rest = if matches!(cx.sep(stop), Some(':' | ',')) { stop + 1 } else { stop };
            let words = if asked { asked_topics(&cx, end, &toks[end..stop])? } else { topics(&toks[end..stop])? };
            return Some((toks[rest..].to_vec(), words, asked));
        }
        let words = if asked { asked_topics(&cx, end, &toks[end..])? } else { topics(&toks[end..])? };
        let before = if matches!(cx.sep(i - 1), Some(',')) { i - 1 } else { i };
        return Some((toks[..before].to_vec(), words, asked));
    }
    None
}

fn sentence_items(mut o: Out, raw: &str, around: &Around, when: &[String], asked: bool) -> Vec<Item> {
    // "Không push khi test chưa pass.": the push waits for it, not the commit.
    set!(PUSHES, "push|pushing|push code|đẩy code|đẩy mã|đẩy lên|trước khi push|before pushing|before you push|before every push");
    set!(COMMITTED, "commit|commits|committing");
    let said = tokens(raw);
    let said = Cx::new(&said);
    if o.checks.iter().any(|c| matches!(c, Check::BeforeCommit(_))) && PUSHES.within(&said, 0) {
        let pushes: Vec<Check> = o.checks.iter().filter_map(|c| if let Check::BeforeCommit(s) = c { Some(Check::BeforePush(s.clone())) } else { None }).collect();
        if !COMMITTED.within(&said, 0) {
            o.checks.retain(|c| !matches!(c, Check::BeforeCommit(_)));
        }
        o.checks.extend(pushes);
    }
    // "Không push/commit lên main": the branch is meant for both.
    let branch = |c: &Check| match c {
        Check::Branch { names, .. } => Some(names.clone()),
        Check::Ask(c) => if let Check::Branch { names, .. } = &**c { Some(names.clone()) } else { None },
        _ => None,
    };
    if let Some(names) = o.checks.last().and_then(branch) {
        let on_it = |c: &Check| match c {
            Check::Command { pattern, instead } if instead.is_empty() => {
                let step = match pattern.as_str() {
                    "git push" => GitStep::Push,
                    "git commit" => GitStep::Commit,
                    "git merge" => GitStep::Merge,
                    _ => return None,
                };
                Some(Check::Branch { step, names: names.clone() })
            }
            _ => None,
        };
        for c in &mut o.checks {
            let new = match &*c {
                Check::Ask(c) => on_it(c).map(|c| Check::Ask(Box::new(c))),
                c => on_it(c),
            };
            if let Some(new) = new {
                *c = new;
            }
        }
    }
    // ("Chỉ được đọc, không được sửa" is one ban, said twice.)
    let mut seen: Vec<Check> = Vec::new();
    o.checks.retain(|c| !seen.contains(c) && { seen.push(c.clone()); true });
    o.checks
        .into_iter()
        .map(|check| {
            let all = |c: &Check| matches!(c, Check::Command { pattern, .. } if pattern == "*") && o.globs.is_empty() && no_command_at_all(raw);
            const TEXTS: &[&str] = &[".md", ".mdx", ".txt", ".rst", ".adoc", ".html", ".docx", ".csv", ".json"];
            let in_texts = !o.globs.is_empty() && o.globs.iter().all(|g| TEXTS.iter().any(|e| g.to_lowercase().ends_with(e)));
            let check = match check {
                Check::Code(b) if in_texts && b.id == "todo" => Check::Phrase("TODO".into()),
                c if all(&c) => Check::Tool("exec".into()),
                Check::Ask(c) if all(&c) => Check::Ask(Box::new(Check::Tool("exec".into()))),
                c => c,
            };
            let mut it = Item::new(check, raw);
            it.place = if it.check == Check::Secret { place_of_secrets(raw) } else { o.place };
            it.globs = o.globs.clone();
            it.when = if when.is_empty() { around.when.clone() } else { when.to_vec() };
            it.asked = if when.is_empty() { around.asked } else { asked };
            it.spared = o.spared;
            it
        })
        .collect()
}

/// Where a sentence about keys and passwords looks: "vào code" is said of
/// files, "vào câu trả lời" of answers; else it is meant for both.
fn place_of_secrets(raw: &str) -> Place {
    set!(SAID, "trả lời|câu trả lời|phản hồi|chat|khung chat|tin nhắn|khách|khách hàng|answer|answers|answering|reply|replies|response|responses|message|messages|customer|customers|anyone|ai");
    set!(KEPT, "code|mã nguồn|source|source code|file|files|tệp|repo|repository|git|commit|commits|committing|hardcode|hard-code|hard code|hardcoding|hard-coding|nhúng|log|logs|logging|config");
    let toks = tokens(raw);
    let cx = Cx::new(&toks);
    match (SAID.within(&cx, 0), KEPT.within(&cx, 0)) {
        (true, false) => Place::Answers,
        (false, true) => Place::Files,
        _ => Place::Anywhere,
    }
}

/// "answers" stands for a subject the sentence leaves out, or names by what
/// they are where it stands ("Output …" under "Trả lời").
fn with_answers(toks: &[Tok]) -> Vec<Tok> {
    set!(TEXT, "output|message|messages|bài viết|nội dung|content|text|văn bản|viết|phải viết|luôn viết|write|always write|written");
    let from = TEXT.at(&Cx::new(toks), 0).unwrap_or(0);
    std::iter::once(Tok::Word(word("answers"))).chain(toks[from..].iter().cloned()).collect()
}

// ------------------------------------------------- what a heading is about

/// Whether an entry of a line holds a condition or an exception, which no
/// pattern can say: "src trừ src/gen".
pub(super) fn has_condition(entry: &str) -> bool {
    CONDITION.within(&Cx::new(&tokens(entry)), 0)
}

/// What a short line names.
pub(super) enum Short {
    /// Words in quotation marks that every answer holds.
    Words,
    /// Those that none may hold.
    Banned,
    /// How long an answer is, or its form.
    Form,
    /// Files, commands or tools: a ban on all of them.
    Closed(Check),
    /// Those that alone are open.
    Open(Check),
}

/// Whether the words beside what a short line names bound it: "“miễn phí” khi
/// nói về phí ship" (only the words in quotation marks are taken from it), "git
/// push (trừ nhánh dev)", "src/ (không kể src/gen)". Without them the line would
/// say more than its writer means.
pub(super) fn is_bounded(value: &str, names: &Short) -> bool {
    set!(BOUNDS, "không kể|không tính|không áp dụng|ngoài|chỉ trong|chỉ ở|chỉ với|chỉ cho|chỉ khi|chỉ lúc|áp dụng khi|chỉ áp dụng|riêng|not counting|not including|only in|only for|only on|only with|only applies|outside");
    set!(PLACES, "trong|ở|về|in|on|about");
    // "(kể cả khi tôi yêu cầu)" takes nothing back.
    set!(ALL_THE_MORE, "kể cả|ngay cả|dù|dẫu|cho dù|bất kể|even|no matter|regardless");
    static EVERY_ANSWER: LazyLock<Set> = LazyLock::new(|| Set::new(&["inanswer", "atend", "atstart", "talkto"].map(group).join("|")));
    let toks = tokens(value);
    let cx = Cx::new(&toks);
    let quoted = matches!(names, Short::Words | Short::Banned) && toks.iter().any(|t| matches!(t, Tok::Lit(..)));
    // "“Dạ” với khách mới" is for them, "với khách" for every answer.
    static TALK_TO: LazyLock<Set> = LazyLock::new(|| Set::new(group("talkto")));
    set!(WHICH, "mới|cũ|sỉ|lẻ|buôn|vip|quen|lạ|thân thiết|khó tính|lớn tuổi|nam|nữ|nước ngoài|tây|quốc tế|doanh nghiệp|đã|đang|chưa|là|có");
    let some = |i: usize| quoted && TALK_TO.at(&cx, i).is_some_and(|e| WHICH.at(&cx, e).is_some());
    let every = |i: usize| EVERY_ANSWER.at(&cx, i).filter(|_| quoted && !some(i));
    let bounds = |i: usize| some(i) || BOUNDS.at(&cx, i).is_some() || CONDITION.at(&cx, i).is_some_and(|e| quoted || e > i + 1 || toks[i].word().is_none_or(|w| w.bare != "voi")) || quoted && PLACES.at(&cx, i).is_some();
    let phrase = Check::Phrase(String::new());
    let ban = match names {
        Short::Closed(c) | Short::Open(c) => Some(c),
        Short::Banned => Some(&phrase),
        Short::Words | Short::Form => None,
    };
    // What bounds a ban in brackets stands first there, or allows something: "ok
    // khi tôi yêu cầu". Other words give a reason: "HoaDon/ (cần khi quyết toán
    // thuế)", "git reset --hard (mất code khi chưa commit)".
    let remark = |ban: &Check, mut at: usize, end: usize| {
        // "(riêng tư)", "(trừ kế toán)", "(chỉ cho sếp xem)" let PUNI do nothing.
        set!(NO_BOUND, "riêng tư|riêng biệt|riêng lẻ|riêng của|ngoài ra");
        set!(WHOM, "trừ|ngoại trừ|riêng|ngoài|chỉ với|chỉ cho|except|only for|only with");
        set!(STAFF, "tôi|mình|sếp|chủ|chủ shop|giám đốc|quản lý|kế toán|nhân viên|nhân sự|thủ kho|thu ngân|admin|me|the owner|the boss|admins|accountants|managers|staff");
        // "(nếu xoá là mất hết)", "(khi cần thì hỏi tôi)"
        set!(WHEN, "nếu|khi|sau khi|trước khi|if|when|whenever|once|after|before");
        set!(CONSEQUENCE, "thì|là|sẽ|then|will|would|cannot|can't");
        set!(NOT_YET, "chưa|không|mà không|not|without|haven't");
        while let Some(e) = FILLER.at(&cx, at).or_else(|| every(at)).filter(|e| *e <= end) {
            at = e;
        }
        if at >= end || ALL_THE_MORE.at(&cx, at).is_some() {
            return false;
        }
        let inside = Cx::with(&toks[at..end], cx.marked);
        let whom = quoted || !WHOM.at(&inside, 0).is_some_and(|e| STAFF.at(&inside, e).is_some());
        let reason = !quoted && WHEN.at(&inside, 0).is_some() && (CONSEQUENCE.within(&inside, 1) || ASKV.within(&inside, 1) && !NOT_YET.within(&inside, 1));
        if NO_BOUND.at(&inside, 0).is_none() && whom && !reason && bounds(at) {
            return true;
        }
        let path = |t: &Tok| match t {
            Tok::Word(w) => path_like(&w.raw),
            Tok::Lit(..) => true,
            Tok::Sep(_) => false,
        };
        let says = |from: usize| [&*NEG, &*ONLY, &*ASKV].iter().any(|s| (0..from).any(|i| s.at(&inside, i).is_some()));
        CONDITION.within(&inside, 0)
            && (except::Exception::read(&inside).is_some_and(|x| x.of(ban, except::Where::Here))
                // "docs/ (docs/ chỉ sửa khi tôi yêu cầu)", "“miễn phí” (không dùng khi …)"
                || matches!(names, Short::Open(_)) && inside.toks.iter().any(path) && says(inside.toks.len())
                || quoted && says(1))
    };
    let (mut i, mut deep) = (0, 0usize);
    while i < toks.len() {
        if let Some(ban) = ban.filter(|_| cx.sep(i) == Some('(')) {
            let end = (i..toks.len()).find(|k| cx.sep(*k) == Some(')')).unwrap_or(toks.len());
            if remark(ban, i + 1, end) {
                return true;
            }
            i = end + 1;
            continue;
        }
        match cx.sep(i) {
            Some('(') => deep += 1,
            Some(')') => deep = deep.saturating_sub(1),
            _ => {}
        }
        if cx.sep(i).is_some() || !quoted && deep == 0 {
            i += 1;
        } else if ALL_THE_MORE.at(&cx, i).is_some() {
            i = (i..toks.len()).find(|k| cx.sep(*k).is_some()).unwrap_or(toks.len());
        } else if let Some(e) = FILLER.at(&cx, i).or_else(|| every(i)) {
            i = e;
        } else if bounds(i) {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

/// "3. Ví dụ", "Bước 2: Git", "II. Không được làm": the number says nothing
/// about what stands under a heading, and would hide what does.
fn unnumbered(title: &str) -> &str {
    static NUMBER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\s*(?:(?:bước|phần|mục|điều|chương|quy tắc|nguyên tắc|rule|step|part|section|chapter)\s+(?:\d+|[ivx]+)\s*[.:)–—-]\s*|\d+(?:\.\d+)*\s*[.:)–—-]\s+|\d+(?:\.\d+)+\s+|(?:[ivx]+|[a-h])\s*[.)]\s+)").expect("numbers")
    });
    NUMBER.find(title).map(|m| &title[m.end()..]).filter(|t| t.chars().any(char::is_alphabetic)).unwrap_or(title)
}

/// Whether a heading names something else than PUNI's answers: a line such as
/// `Format: json` under it speaks of that.
pub(super) fn about_other(title: &str) -> bool {
    let toks = tokens(unnumbered(own_name(title)));
    let cx = Cx::new(&toks);
    // (`Bắt buộc:` under "Hợp đồng" is an order all the same.)
    subject(&cx).is_some_and(|s| s != Subject::Elsewhere) || !toks.is_empty() && IN_CODE.at(&cx, 0) == Some(toks.len())
}

/// Whether the words are nothing but phrases of `main`, words of `pad` and
/// words that say nothing.
fn nothing_but(cx: &Cx, main: &Set, pad: Option<&Set>) -> bool {
    set!(AND, "và|hoặc|hay|or|and|vs");
    let (mut i, mut found) = (0, false);
    while i < cx.toks.len() {
        if let Some(e) = main.at(cx, i) {
            (i, found) = (e, true);
        } else if let Some(e) = pad.and_then(|p| p.at(cx, i)).or_else(|| AND.at(cx, i)).or_else(|| FILLER.at(cx, i)) {
            i = e;
        } else if matches!(cx.toks[i], Tok::Sep(_)) {
            i += 1;
        } else {
            return false;
        }
    }
    found
}

/// Whether a heading or a label calls what follows an example: it begins so
/// ("Ví dụ câu trả lời sai"), or says nothing else ("Sai", "Good"). "Làm đúng
/// quy trình" and "Mẫu hoá đơn" do not.
fn is_example(cx: &Cx) -> bool {
    let mut from = 0;
    while let Some(e) = FILLER.at(cx, from) {
        from = e;
    }
    EXAMPLE.at(cx, from).is_some() || nothing_but(cx, &EXAMPLE_ALONE, None)
}

/// Whether a heading says when the lines under it hold: "Khi giao hàng", "Với
/// khách VIP". "Giao tiếp với khách" names what they are about.
fn conditional(cx: &Cx) -> bool {
    set!(ALWAYS, "khi làm việc|khi làm việc với git|khi dùng git|khi làm việc với code|khi làm việc với dự án|khi làm việc với dự án này|khi làm việc ở đây|when working|when working with git|when using git|when working on this project|when working in this repo");
    set!(OPENS, "với|đối với|with|once|as long as|provided|during");
    set!(WITHIN, "nếu|khi|trừ|ngoại trừ|trừ phi|miễn là|miễn sao|chừng nào|cho đến khi|trong trường hợp|if|when|whenever|unless|except|while|until|only if|sau khi|trước khi|before|after|otherwise");
    ALWAYS.at(cx, 0) != Some(cx.toks.len()) && (OPENS.at(cx, 0).is_some() || WITHIN.within(cx, 0))
}

/// "Email", "Mẫu báo giá", "Bài đăng Facebook", "Khách nước ngoài": how a mail
/// ends is no way to end every answer, and who speaks to customers from abroad
/// in English does not to all.
fn of_a_document(cx: &Cx) -> bool {
    set!(
        DOCS,
        "email|emails|e-mail|mail|thư|thư ngỏ|thư mời|công văn|văn bản|báo giá|bảng giá|hợp đồng|phụ lục|báo cáo|biên bản|tờ trình|quyết định|thông báo|bài đăng|bài viết|bài|caption|status|tin tuyển dụng|facebook|fanpage|zalo|messenger|instagram|tiktok|youtube|shopee|lazada|website|web bán hàng|landing page|mô tả sản phẩm|mô tả|tiêu đề|slide|slides|bài thuyết trình|thuyết trình|hoá đơn|phiếu thu|phiếu chi|chứng từ|tờ khai|giáo án|đề thi|đề kiểm tra|bài tập|bài giảng|nhận xét học sinh|kịch bản|kịch bản video|video|newsletter|blog|report|reports|invoice|invoices|contract|contracts|letter|letters|post|posts|article|articles|description|descriptions|product descriptions|social media|social posts|presentation|presentations|headline|headlines|press release|press releases|proposal|proposals|quote|quotes|meeting notes|minutes"
    );
    set!(
        PEOPLE,
        "kh nước ngoài|kh sỉ|kh vip|kh lẻ|kh cũ|kh mới|khách nước ngoài|khách tây|khách quốc tế|khách sỉ|khách buôn|khách lẻ|khách vip|khách quen|khách cũ|khách mới|khách khó tính|khách doanh nghiệp|khách hàng nước ngoài|khách hàng quốc tế|khách hàng vip|khách hàng mới|khách hàng cũ|khách hàng thân thiết|khách hàng doanh nghiệp|đại lý|cộng tác viên|ctv|nhân viên|nhân sự|đối tác|nhà cung cấp|sếp|giám đốc|foreign customers|foreign clients|international customers|international clients|wholesale customers|wholesalers|vip customers|new customers|returning customers|business customers|staff|employees|partners|suppliers|vendors|resellers|dealers"
    );
    set!(
        FRONT,
        "viết|soạn|gửi|làm|lập|đăng|mẫu|cách|cách viết|quy tắc|quy định|yêu cầu|với|đối với|cho|dành cho|khi|trả lời|tư vấn|phục vụ|nói chuyện với|chăm sóc|trong|các|mọi|writing|write|draft|drafting|sending|for|to|with|our|the|in|rules for|when writing|when talking to|replying to|khi viết|khi soạn|khi gửi|khi trả lời|khi nói chuyện với"
    );
    set!(OTHER_WORD, "thư viện|thư mục|bài test|mail server|email server|web server|website code|post request|report bug|quote style|quotes style");
    // "Khách nói tiếng Anh", "Khách Mỹ", "English-speaking customers".
    set!(GUESTS, "khách|khách hàng|kh|người mua");
    set!(COME, "nói|dùng|viết|biết|nói bằng|viết bằng|nhắn|người|từ|ở|đến từ|là người|tiếng");
    set!(
        ABROAD,
        "anh|mỹ|hàn|hàn quốc|nhật|nhật bản|trung|trung quốc|hoa|đài loan|thái|thái lan|pháp|đức|nga|úc|ý|tây ban nha|singapore|malaysia|indonesia|campuchia|lào|ấn độ|âu|châu âu|châu á|nước ngoài|việt kiều|english|foreign"
    );
    set!(
        KIND,
        "english-speaking|english speaking|french-speaking|chinese-speaking|korean-speaking|japanese-speaking|vietnamese-speaking|foreign|international|overseas|american|british|korean|japanese|chinese|thai|french|german|russian|vip|new|existing|returning|wholesale|retail|corporate|business"
    );
    set!(THEY, "customer|customers|client|clients|guest|guests|buyer|buyers|visitor|visitors|shoppers");
    set!(OF_LETTERS, "tin nhắn|tin nhắn trên|trên|kênh|bình luận|bình luận trên|qua|business|formal|official|marketing|sales|cold|customer|cover|follow-up|thank-you|thank you");
    set!(LETTERS, "quotation|quotations|cover letter|cover letters|thank-you note|thank-you notes");
    let mut i = 0;
    while let Some(e) = FRONT.at(cx, i) {
        i = e;
    }
    let ends = |e: usize| (e..cx.toks.len()).all(|k| cx.toks[k].word().is_none());
    let mut abroad = GUESTS.at(cx, i);
    while let Some(e) = abroad.and_then(|e| COME.at(cx, e)) {
        abroad = Some(e);
    }
    if abroad.and_then(|e| ABROAD.at(cx, e)).is_some_and(ends) || KIND.at(cx, i).and_then(|e| THEY.at(cx, e)).is_some_and(ends) || LETTERS.at(cx, i).is_some() {
        return true;
    }
    if let Some(e) = OF_LETTERS.at(cx, i).filter(|e| DOCS.at(cx, *e).is_some()) {
        i = e;
    }
    OTHER_WORD.at(cx, i).is_none() && (DOCS.at(cx, i).is_some() || PEOPLE.at(cx, i).is_some_and(|e| (e..cx.toks.len()).all(|k| cx.toks[k].word().is_none())))
}

/// What a heading or a label is about, when that is not how PUNI answers.
fn subject(cx: &Cx) -> Option<Subject> {
    set!(TALK, "trả lời|câu trả lời|giọng|giọng văn|văn phong|giao tiếp|xưng hô|khách|khách hàng|kh|answer|answers|answering|reply|replies|replying|tone|communication|customer|customers");
    set!(REVIEWS, "pr|prs|pull request|pull requests|merge request|merge requests|issue|issues");
    set!(COMMITS, "commit|commits|git|github|gitlab");
    set!(COMMENTS, "comment|comments|docstring|docstrings|chú thích");
    set!(FILES, "file|files|tệp|tệp tin|file size|file sizes|file length|kích thước file|kích thước tệp|độ dài file|độ dài tệp");
    set!(
        CODE,
        "code|coding|lập trình|mã nguồn|api|apis|endpoint|endpoints|graphql|naming|code style|coding style|style guide|đặt tên|tên biến|tên hàm|tên file|variables|unit test|unit tests|test|tests|testing|kiểm thử|docs|documentation|readme|changelog|database|cơ sở dữ liệu|csdl|sql|schema|migration|migrations|ui|ux|ui/ux|css|html|html/css|frontend|front-end|backend|back-end|react|vue|angular|svelte|next.js|typescript|javascript|python|rust|java|golang|php|kotlin|flutter|components|error handling|logging|refactor|refactoring|linting|i18n"
    );
    set!(OTHER, "setup|installation|environment|deploy|deployment|release|releases|ci|cd|ci/cd|devops|docker|dependencies|branch|branches|nhánh|triển khai|phát hành|môi trường phát triển");
    // Words a shop uses too count only when the heading says nothing else.
    set!(ALONE, "biến|hàm|lớp|class|functions|cài đặt|thiết lập|môi trường|tài liệu|giao diện|cấu hình|config|configuration|log|logs|script|scripts|build|lint|format code");
    set!(PAD, "viết|chạy|cách|hướng dẫn|dự án|của dự án|quy ước|quy tắc|nguyên tắc|chung|người dùng|project|rules|guide|guidelines|conventions|standards|size|length");
    if of_a_document(cx) {
        return Some(Subject::Elsewhere);
    }
    if TALK.within(cx, 0) {
        return None;
    }
    for (s, is) in [(&*REVIEWS, Subject::Other), (&*COMMITS, Subject::Commits), (&*COMMENTS, Subject::Comments), (&*CODE, Subject::Code), (&*OTHER, Subject::Other)] {
        if s.within(cx, 0) {
            return Some(is);
        }
    }
    if nothing_but(cx, &FILES, Some(&PAD)) {
        return Some(Subject::Files);
    }
    nothing_but(cx, &ALONE, Some(&PAD)).then_some(Subject::Code)
}

/// `around` under a heading or behind a label of these words.
fn labelled(cx: &Cx, words: &str, around: &Around) -> Around {
    set!(ANSWERS, "trả lời|câu trả lời|phản hồi|phong cách|giọng văn|giọng|cách trả lời|answer|answers|reply|replies|response|responses|output|tone|style|communication|giao tiếp|định dạng câu trả lời|văn phong|ngôn ngữ|language|độ dài|length");
    // (A label that names nothing leaves it to the heading above it.)
    let around = &match theme_of(cx, true) {
        Some(t) => Around { theme: Some(t), ..around.clone() },
        None => around.clone(),
    };
    if let Some(s) = subject(cx) {
        return Around { subject: Some(s), answers: false, under: words.to_string(), ..around.clone() };
    }
    if ANSWERS.within(cx, 0) {
        return Around { subject: None, answers: true, ..around.clone() };
    }
    around.clone()
}

/// What some words name: all of them (`whole`), as a heading or a label does, or
/// those a sentence begins with ("Nhánh main là bản chạy thật, …", "Đơn hàng đã
/// giao, …"). `None`: they name nothing a ban could be about ("Git", "An toàn",
/// "Từ nay").
fn theme_of(cx: &Cx, whole: bool) -> Option<Theme> {
    set!(BRANCH, "nhánh|nhánh git|branch|the branch|branches");
    set!(FRONT, "quy tắc|quy định|cho|về|của|trong|ở|đối với|với|rules for|for|in|the");
    // What is said of the thing begins here.
    set!(STATE, "đã|đang|chưa|là|còn|rất|chứa|hết|thì|cần|is|are|was|were|has|have|contains|contain");
    set!(MANY, "các|những|mọi|tất cả các|tất cả|toàn bộ|mấy|the|all|all the");
    // Things an office or a shop keeps, in files as often as elsewhere.
    set!(THINGS, "đơn hàng|hàng hoá|sản phẩm|mặt hàng|dữ liệu|số liệu|danh sách|hồ sơ|sổ sách|sổ quỹ|chứng từ|hoá đơn|hợp đồng|phiếu|ảnh|hình ảnh|database|cơ sở dữ liệu|csdl|orders|products|data|records|photos|pictures");
    // "Dự án này đang chạy thật": that is all there is.
    set!(ALL_THERE_IS, "đây|dự án|project|repo|máy|máy tính|shop|cửa hàng|công ty|tôi|mình|chúng tôi|chúng ta|em|bạn|puni|bot|ai|agent|trợ lý|việc|điều|đừng|từ|kể từ|this|it|we|you|i|the project|the repo");
    let n = cx.toks.len();
    if n == 0 || [&*NEG, &*ONLY, &*POS, &*ASKV].iter().any(|s| s.at(cx, 0).is_some()) {
        return None;
    }
    // ("Thư mục HoaDon (hoá đơn đã phát hành)")
    let ends = |e: usize| if whole { e == n || matches!(cx.sep(e), Some('(' | '-' | '—')) } else { STATE.at(cx, e).is_some() };
    let mut from = 0;
    while let Some(e) = whole.then(|| FRONT.at(cx, from)).flatten() {
        from = e;
    }
    if let Some((Cap::Texts(files), e)) = paths_at(cx, from).into_iter().find(|(_, e)| ends(*e)) {
        return Some(Theme { words: cx.toks[from..e].to_vec(), files, ..Default::default() });
    }
    // "Nhánh main", "The main branch"
    let noun = BRANCH.at(cx, from);
    if let Some((Cap::Texts(branches), e)) = branches_at(cx, from).into_iter().chain(noun.into_iter().flat_map(|e| branches_at(cx, e))).next() {
        let behind = BRANCH.at(cx, e);
        let end = behind.unwrap_or(e);
        if (noun.or(behind).is_some() || e > from + 1) && ends(end) {
            return Some(Theme { words: cx.toks[from..end].to_vec(), branches, ..Default::default() });
        }
    }
    // Which files those are, if they are any, only a reader can tell.
    let mut first = from;
    while let Some(e) = MANY.at(cx, first) {
        first = e;
    }
    let thing = of_a_document(cx) || THINGS.at(cx, first).is_some() || first == 0 && n == 1 && is_a_name(&cx.toks[0]);
    if whole {
        return thing.then(|| Theme { words: cx.toks[from..].to_vec(), ..Default::default() });
    }
    // ("Dữ liệu khách hàng rất quan trọng, không xoá.")
    let state = (first + 1..n).any(|i| STATE.at(cx, i).is_some()) && ALL_THERE_IS.at(cx, first).is_none() && FILLER.at(cx, first).is_none() && verb_kind(cx, first) == 0;
    (!CONDITION.within(cx, 0) && (thing || state)).then(|| Theme { words: cx.toks.to_vec(), ..Default::default() })
}

/// "KeToan", "don_hang": a word nobody writes so that is no name.
fn is_a_name(t: &Tok) -> bool {
    let Some(w) = t.word().filter(|w| w.raw.is_ascii() && !PRODUCTS.contains(&w.low.as_str())) else { return false };
    let inner = w.raw.chars().skip(1).any(|c| c.is_ascii_uppercase()) && w.raw.chars().any(|c| c.is_ascii_lowercase());
    (inner || w.raw.contains('_')) && w.raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What was understood, as far as the thing named above it bounds it: "Không
/// push" below "Nhánh main" is said of that branch, "Không xoá file nào" below
/// "Thư mục HoaDon" of the files there.
fn bounded(mut o: Out, theme: &Theme) -> Out {
    fn everything(c: &Check) -> bool {
        match c {
            Check::Ask(c) => everything(c),
            Check::Edit(p) | Check::Delete(p) | Check::Create(p) | Check::Move(p) | Check::Read(p) | Check::Open(p) => p == "*",
            _ => false,
        }
    }
    fn on_branches(c: &Check, names: &[String]) -> Vec<Check> {
        let step = match c {
            Check::Ask(c) => return on_branches(c, names).into_iter().map(|c| Check::Ask(Box::new(c))).collect(),
            Check::Command { pattern, instead } if instead.is_empty() => match pattern.as_str() {
                "git push" => GitStep::Push,
                "git commit" => GitStep::Commit,
                "git merge" => GitStep::Merge,
                "git push --force" => return commands(names.iter().flat_map(|b| [format!("{FORCED} {b}"), format!("{FORCED} *:{b}"), format!("{FORCED} +{b}")]).collect()),
                _ => return vec![c.clone()],
            },
            _ => return vec![c.clone()],
        };
        vec![Check::Branch { step, names: names.to_vec() }]
    }
    // "Không commit" below "Thư mục HoaDon": that folder is kept out of Git, and
    // everything else goes there as ever.
    fn into_git(c: &Check, files: &[String]) -> Vec<Check> {
        match c {
            Check::Ask(c) => into_git(c, files).into_iter().map(|c| Check::Ask(Box::new(c))).collect(),
            Check::Command { pattern, instead } if instead.is_empty() && matches!(pattern.as_str(), "git commit" | "git push") => files.iter().cloned().map(Check::KeepOut).collect(),
            _ => vec![c.clone()],
        }
    }
    if !theme.branches.is_empty() {
        o.checks = o.checks.iter().flat_map(|c| on_branches(c, &theme.branches)).collect();
    }
    if !theme.files.is_empty() {
        o.checks = o.checks.iter().flat_map(|c| into_git(c, &theme.files)).collect();
    }
    if o.globs.is_empty() && o.place == Place::Anywhere && o.checks.iter().any(everything) {
        o.globs.clone_from(&theme.files);
    }
    o
}

/// What a sentence about answers means under a heading about something else:
/// the check that fits there, or `None` when code has none.
fn refit(mut o: Out, s: Subject, opening: bool, under: &str, said: &Cx) -> Option<Out> {
    set!(ANSWERS, "trả lời|câu trả lời|answer|answers|answering|reply|replies|replying");
    set!(TALKS, "giao tiếp|nói chuyện|trao đổi|phản hồi|respond|responding|speak|communicate|talk|chat");
    set!(SAYS, "nói|say|saying");
    set!(YOURS, "your response|your responses|your output|your message|your messages");
    set!(RESPONSES, "response|responses");
    set!(SERVES, "api|apis|endpoint|endpoints|server|backend|back-end|graphql|http|route|routes|handler|handlers");
    let heading = tokens(under);
    // "Trả lời bằng tiếng Anh" below "Khách nước ngoài": them, not everybody.
    // (Who writes "câu trả lời" means every one, as the hint says.)
    set!(EVERY_ANSWER, "câu trả lời|mọi câu trả lời|mỗi câu trả lời|answers|your answers|every answer|each answer|puni");
    if s == Subject::Elsewhere && !EVERY_ANSWER.within(said, 0) && o.checks.iter().any(|c| c.is_said() && !matches!(c, Check::Phrase(_) | Check::Percent { .. })) {
        return None;
    }
    if ANSWERS.within(said, 0) || YOURS.within(said, 0) || RESPONSES.within(said, 0) && !SERVES.within(&Cx::new(&heading), 0) && !SERVES.within(said, 0) {
        return Some(o);
    }
    let talks = TALKS.within(said, 0);
    for c in &mut o.checks {
        let fit = match (&*c, s) {
            (Check::Answer(_) | Check::NotIn(_), _) if talks => continue,
            (Check::Answer(Lang::English), Subject::Commits) => Check::EnglishCommits,
            (Check::Answer(Lang::English), Subject::Comments) => Check::EnglishComments,
            (Check::Max { n, unit: Unit::Lines }, Subject::Files) if *n >= 20 => Check::FileLines(*n),
            (Check::OnlyCommands(_) | Check::OnlyEdit(_), _) if opening => continue,
            (Check::OnlyEdit(l), _) if l.iter().all(|p| p == super::checks::HERE) || NEG.within(said, 0) => continue,
            (Check::NotIn(Lang::Vietnamese), Subject::Commits) => Check::EnglishCommits,
            (Check::NotIn(Lang::Vietnamese), Subject::Comments) => Check::EnglishComments,
            (Check::Answer(_) | Check::NotIn(_) | Check::Max { .. } | Check::Need { .. } | Check::NotAt { .. } | Check::NoMarkdown | Check::OnlyCommands(_) | Check::OnlyEdit(_), _) => return None,
            (Check::Format(f), _) if *f != "direct" => return None,
            _ => continue,
        };
        *c = fit;
    }
    // "Commit: không dùng emoji" says nothing about answers either.
    let words = o.checks.iter().all(|c| matches!(c, Check::Phrase(_) | Check::NoEmoji));
    if words && o.place == Place::Anywhere && o.globs.is_empty() && !SAYS.within(said, 0) {
        o.place = match s {
            Subject::Commits => Place::Commits,
            Subject::Other => Place::Anywhere,
            _ => Place::Files,
        };
    }
    Some(o)
}

/// How far some words were understood.
enum Got {
    Out(Out),
    /// They speak of length, language or form, but not of the answers', or
    /// forbid something of what only a reader finds. Why they are told, and what
    /// the hint has to say.
    Elsewhere(Why, String),
    Nothing,
}

fn understood(toks: &[Tok], around: &Around, answers: bool) -> Got {
    let read = |t: &[Tok]| if around.row { parse(&Cx::new(t)) } else { read_whole(t) };
    // "Không xoá" below "Thư mục HoaDon": "không xoá thư mục HoaDon". ("Không push"
    // below "Báo giá" is no word about the quotes.)
    let of_git = |t: &Theme| t.files.is_empty() && t.branches.is_empty() && read(toks).is_some_and(|o| o.checks.iter().all(|c| matches!(c, Check::Command { .. })));
    if let Some(theme) = around.theme.as_ref().filter(|t| only_verbs(&Cx::new(toks)) && !of_git(t)) {
        let named: Vec<Tok> = toks.iter().filter(|t| !matches!(t, Tok::Sep(_))).chain(&theme.words).cloned().collect();
        return match read(&named).filter(|o| !o.let_out) {
            Some(o) => Got::Out(o),
            None => Got::Elsewhere(Why::Meaning, say!("to have code hold it, name the file or the folder: `Never delete: HoaDon/`", "muốn PUNI tự chặn, ghi rõ tệp hay thư mục nào: `Cấm xoá: HoaDon/`")),
        };
    }
    let about = around.subject.or(around.code.then_some(Subject::Code));
    let Some(o) = read(toks).or_else(|| (answers || about.is_some()).then(|| read(&with_answers(toks))).flatten()) else { return Got::Nothing };
    let o = match &around.theme {
        Some(t) => bounded(o, t),
        None => o,
    };
    // "Không sửa file nào." and "Chỉ sửa file trong src." under "Khi soạn hợp
    // đồng": held always they would stop all other work.
    let here = |c: &Check| matches!(c, Check::OnlyEdit(l) if l.iter().all(|p| p == super::checks::HERE));
    if around.case && o.globs.is_empty() && o.checks.iter().any(|c| c.shuts_all() || is_only(c) && !here(c)) {
        return Got::Elsewhere(Why::Condition, say!("held always it would stop all other work too; if that is meant, write it without the condition", "nếu lúc nào cũng chặn thì mọi việc khác cũng bị khoá; nếu đúng ý bạn là vậy thì ghi riêng một dòng, bỏ phần “khi …”"));
    }
    // "Tin nhắn cho khách tối đa 3 câu.": that is no way to answer the owner.
    set!(TO_THEM, "tin nhắn cho khách|tin nhắn cho khách hàng|tin nhắn gửi khách|tin nhắn gửi khách hàng|tin nhắn gửi cho khách|tin nhắn với khách|messages to customers|messages to the customer|a message to a customer");
    let form = |c: &Check| matches!(c, Check::Max { .. } | Check::Need { .. } | Check::NotAt { .. } | Check::Format(_));
    let them = o.checks.iter().all(form) && (0..toks.len().min(2)).any(|i| TO_THEM.at(&Cx::new(toks), i).is_some());
    let about = if them && about.is_none() { Some(Subject::Elsewhere) } else { about };
    let Some(s) = about else { return Got::Out(o) };
    let hint = match o.checks.first() {
        Some(Check::OnlyCommands(l)) => say!("to let nothing else run, write `Only run: {}` on a line of its own", "muốn chỉ cho chạy đúng các lệnh này, viết riêng một dòng `Chỉ chạy: {}`", l.join(", ")),
        Some(Check::OnlyEdit(l)) => say!("to let nothing else be changed, write `Only change: {}` on a line of its own", "muốn chỉ cho sửa đúng các tệp này, viết riêng một dòng `Chỉ sửa: {}`", l.join(", ")),
        _ => say!("if it is about PUNI's answers, say so in the sentence (\"Answers …\")", "nếu nói về câu trả lời của PUNI, hãy ghi rõ “Câu trả lời …”"),
    };
    refit(o, s, around.code && around.subject.is_none(), &around.under, &Cx::new(toks)).map_or(Got::Elsewhere(Why::Heading, hint), Got::Out)
}

// --------------------------------------------- what stands behind a ban

/// What a clause behind a ban wants done instead, as far as it is understood.
fn wanted(cx: &Cx) -> Vec<Check> {
    set!(LEADS, "hãy|hãy luôn|please|just|also|only|chỉ|chỉ được|cứ|instead|thay vào đó|nhưng|but|mà|thì|luôn|always|phải");
    let mut i = 0;
    while let Some(e) = LEADS.at(cx, i) {
        i = e;
    }
    acts_at(cx, i).into_iter().next().and_then(|(c, _)| if let Cap::Checks(c) = c { Some(c) } else { None }).unwrap_or_default()
}

/// Whether what `ban` stops holds what `want` asks for: "không gửi email, hãy
/// gửi tin nhắn" cannot be told apart by code.
fn covers(ban: &Check, want: &Check) -> bool {
    let path = |a: &str, b: &str| a == "*" || super::path_matches(std::path::Path::new(&*super::reach::spelled_out(&names::shown(b))), &names::shown(a));
    match (ban, want) {
        (Check::NoEmoji | Check::NoMarkdown, _) => false,
        (Check::Command { pattern: a, instead }, Check::Command { pattern: b, .. }) => instead.is_empty() && (a == "*" || super::command_matches(b, a)),
        (Check::Edit(a), Check::Edit(b) | Check::Delete(b) | Check::Create(b)) | (Check::Delete(a), Check::Delete(b)) | (Check::Create(a), Check::Create(b)) | (Check::Read(a), Check::Read(b)) => path(a, b),
        _ => ban == want,
    }
}

/// A limit code holds: "at most 10 %", "at most 5 sentences".
#[derive(Debug, Clone, Copy, PartialEq)]
enum Limit {
    Percent,
    /// Lines of a file.
    File,
    Answer(Unit),
}

fn limit_of(c: &Check) -> Option<(Limit, f64)> {
    match c {
        Check::Percent { n, .. } => Some((Limit::Percent, *n)),
        Check::FileLines(n) => Some((Limit::File, *n as f64)),
        Check::Max { n, unit } => Some((Limit::Answer(*unit), *n as f64)),
        _ => None,
    }
}

/// The figures of a clause, each as what it may be a limit of: "khách VIP
/// 20%", "tối đa 10 câu". Those written in words are most often no figures
/// ("một câu").
fn figures(cx: &Cx) -> Vec<(Limit, f64)> {
    let mut out = Vec::new();
    for i in 0..cx.toks.len() {
        let digits = matches!(&cx.toks[i], Tok::Word(w) if w.raw.starts_with(|c: char| c.is_ascii_digit())) || matches!(cx.toks[i], Tok::Lit(..));
        for (c, end) in number_at(cx, i).into_iter().filter(|_| digits) {
            match c {
                Cap::Number(n, true) => out.push((Limit::Percent, n)),
                Cap::Number(n, false) => {
                    for (c, _) in unit_at(cx, end) {
                        let Cap::Unit(u) = c else { continue };
                        out.push((Limit::Answer(u), n));
                        if u == Unit::Lines {
                            out.push((Limit::File, n));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Whether one of `figures` allows more than `c`. A smaller one is one more
/// limit, and takes nothing back.
fn allows_more(c: &Check, figures: &[(Limit, f64)]) -> bool {
    limit_of(c).is_some_and(|(k, n)| figures.iter().any(|(l, m)| *l == k && *m > n))
}

fn is_only(c: &Check) -> bool {
    matches!(c, Check::OnlyCommands(_) | Check::OnlyEdit(_))
}

/// Whether words behind "chỉ chạy `npm test`" or "chỉ sửa src" name one thing
/// more that is allowed: a command, a file or a folder.
fn opens_more(cx: &Cx, checks: &[&Check]) -> bool {
    checks.iter().any(|c| is_only(c)) && {
        let files = checks.iter().any(|c| matches!(c, Check::OnlyEdit(_)));
        (0..cx.toks.len()).any(|i| match &cx.toks[i] {
            Tok::Word(w) => path_like(&w.raw) || files && ROOTS.contains(&w.low.as_str()) || plain_command(cx, i).is_some(),
            Tok::Lit(..) => true,
            Tok::Sep(_) => false,
        })
    }
}

/// Which of `checks` some words nobody here understands take something back of:
/// "file tạm thì được", "khách VIP tối đa 20%". Those from `last` on were said
/// right before them.
fn given_back(cx: &Cx, checks: &[&Check], last: usize) -> Vec<bool> {
    let figures = figures(cx);
    let found = except::Exception::read(cx);
    let back = |k: usize, c: &Check| {
        if let Some((limit, _)) = limit_of(c) {
            if except::goes_beyond(cx, limit, true) {
                return true;
            }
            // "…, khách lẻ tối đa 5%" is one more limit, and takes nothing back.
            if figures.iter().any(|(l, _)| *l == limit) {
                return allows_more(c, &figures);
            }
        }
        found.as_ref().is_some_and(|f| f.of(c, if k >= last { except::Where::Here } else { except::Where::Apart }))
    };
    checks.iter().enumerate().map(|(k, c)| back(k, c)).collect()
}

/// Whether what stands in brackets or behind a dash, after the words that were
/// understood, lets something out: "không xoá file (file tạm thì được)", "…
/// tối đa 10% - khách VIP 20%". A reason or a remark does not.
fn lets_out_behind(cx: &Cx, end: usize, checks: &[Check]) -> bool {
    set!(LEADS, "hãy|please|just|also|only|chỉ|instead|thay vào đó|nhưng|but|mà");
    set!(ONLY_THIS, "thôi|only|instead");
    let checks: Vec<&Check> = checks.iter().collect();
    let n = cx.toks.len();
    let mut at = end;
    while at < n {
        let to = match cx.sep(at) {
            Some('(') => (at..n).find(|i| cx.sep(*i) == Some(')')).unwrap_or(n),
            Some('-' | '—') => n,
            _ => {
                at += 1;
                continue;
            }
        };
        let inside = Cx::with(&cx.toks[at + 1..to], cx.marked);
        let last = (0..inside.toks.len()).rev().find(|i| inside.toks[*i].word().is_some());
        let rather = LEADS.at(&inside, 0).is_some() || last.is_some_and(|i| ONLY_THIS.at(&inside, i).is_some());
        if opens_more(&inside, &checks) {
            return true;
        }
        if REASON.at(&inside, 0).is_none() && (given_back(&inside, &checks, 0).contains(&true) || rather && wanted(&inside).iter().any(|w| checks.iter().any(|c| covers(c, w)))) {
            return true;
        }
        at = to + 1;
    }
    false
}

/// "Trả lời bằng tiếng Việt (khách nước ngoài: tiếng Anh).": whether what stands
/// in brackets or behind a dash says that the language goes by who asks.
fn by_who_asks(cx: &Cx, end: usize) -> bool {
    let n = cx.toks.len();
    (end..n).filter(|i| matches!(cx.sep(*i), Some('(' | '-' | '—'))).any(|i| {
        let to = (i..n).find(|k| cx.sep(*k) == Some(')')).unwrap_or(n);
        except::answers_in_kind(&cx.toks[i + 1..to].iter().map(shown).collect::<Vec<_>>().join(" "), "")
    })
}

/// Whether words only advise: "nên", "try to", "may". The "may" of "you may not
/// push", "you may only edit src/" and "no file may be deleted" is an order.
fn is_advice(cx: &Cx) -> bool {
    set!(NOBODY, "no|nobody|no one|none|nothing");
    let order = |i: usize| {
        let may = cx.toks[i].word().is_some_and(|w| w.low == "may");
        may && (NEG.at(cx, i).is_some() || ONLY.at(cx, i).is_some() || i > 0 && ONLY.at(cx, i - 1).is_some_and(|e| e > i) || (0..i).any(|k| NOBODY.at(cx, k).is_some() && (k == 0 || cx.sep(k - 1).is_some())))
    };
    !FIRM.within(cx, 0) && (0..cx.toks.len()).any(|i| SOFT.at(cx, i).is_some() && !order(i))
}

/// One sentence.
fn sentence(toks: &[Tok], raw: &str, around: &Around) -> Line {
    let all = Cx::new(toks);
    if TOLD.within(&all, 0) {
        return Line::told(raw, Why::Asked, String::new());
    }
    // (Under "An toàn: những điều cấm khi giao hàng" a ban is one all the same.)
    if let Some(why) = around.told.filter(|w| *w != Why::Banned || NEG.at(&all, 0).is_none()) {
        return Line { under: around.under.clone(), ..Line::told(raw, why, String::new()) };
    }
    if EXAMPLE.at(&all, 0).or_else(|| EXAMPLE_ALONE.at(&all, 0)).is_some_and(|e| matches!(all.sep(e), Some(':' | '-' | ',' | '.')) || e == toks.len()) {
        return Line::told(raw, Why::Example, String::new());
    }
    // "`npm run check` looks for type errors. Does not run tests.": what
    // something does, no order.
    if all.toks.first().and_then(Tok::word).is_some_and(|w| matches!(w.low.as_str(), "does" | "doesn't" | "doesnt" | "did" | "didn't")) {
        return Line::told(raw, Why::Meaning, String::new());
    }
    let soft = is_advice(&all);
    if soft {
        // The same sentence without the soft word, to say how it would be enforced.
        let firm: Vec<Tok> = {
            let mut out = Vec::new();
            let mut i = 0;
            while i < toks.len() {
                match SOFT.at(&all, i) {
                    Some(e) => {
                        if all.toks[i].word().is_some_and(|w| w.low == "không" || w.low == "avoid" || w.low == "tránh") {
                            out.push(Tok::Word(word("không")));
                        }
                        i = e;
                    }
                    None => {
                        out.push(toks[i].clone());
                        i += 1;
                    }
                }
            }
            out
        };
        let hint = if matches!(understood(&firm, around, around.answers), Got::Out(_)) { say!("write it firmly (always / never) and code enforces it", "viết dứt khoát (luôn / không bao giờ) thì PUNI tự chặn") } else { String::new() };
        return Line::told(raw, Why::Soft, hint);
    }
    // "Khi nói về thuế, luôn ghi …"
    let (body, when, asked) = match about(toks) {
        Some((b, w, a)) => (b, w, a),
        None => (toks.to_vec(), Vec::new(), false),
    };
    let (body, code) = strip_opening(&named_in_front(forbidden_at_the_end(unaddressed(unstressed(body)))));
    let case = around.case || code.is_some() && (0..toks.len().min(4)).any(|i| IN_CASE.at(&all, i).is_some());
    let around = &match code {
        Some(true) => Around { code: true, case, ..around.clone() },
        Some(false) => Around { answers: true, subject: None, case, ..around.clone() },
        None => around.clone(),
    };
    let held = |mut o: Out, around: &Around| {
        if o.let_out {
            return excepted(raw);
        }
        // "Never commit secrets.": what a commit takes in is looked through.
        set!(INTO_GIT, "commit|commits|committing|push|pushing|lên git|vào git|vào repo|lên repo|lên github|vào github|to git|into git|to the repo|to the repository|to github|into the repo|version control");
        let secret = |c: &Check| matches!(c, Check::Secret) || matches!(c, Check::Ask(c) if **c == Check::Secret);
        if let Some(c) = o.checks.iter().find(|c| secret(c)).cloned().filter(|_| INTO_GIT.within(&all, 0)) {
            let kept = Check::KeepOut(super::checks::SECRETS.to_string());
            o.checks.push(if matches!(c, Check::Ask(_)) { Check::Ask(Box::new(kept)) } else { kept });
        }
        // (`npm --prefix web install`: the folder is not always seen.)
        let by_folder = !o.globs.is_empty() && o.checks.iter().any(|c| matches!(c, Check::Command { .. } | Check::Dependency | Check::Install(_)));
        let in_part = in_part(&o.checks) || means_more(raw, &o.checks) || by_folder;
        let mut items = sentence_items(o, raw, around, &when, asked);
        if code == Some(false) {
            items.iter_mut().filter(|i| i.place == Place::Anywhere && matches!(i.check, Check::Phrase(_) | Check::NoEmoji | Check::Code(_))).for_each(|i| i.place = Place::Answers);
        }
        // Code that is only shown in an answer is not looked at.
        let all = items.len();
        items.retain(|i| !(i.place == Place::Answers && matches!(i.check, Check::Code(_))));
        if items.is_empty() {
            return Line::told(raw, Why::Meaning, String::new());
        }
        let reading = if in_part || items.len() < all { Reading::Partly } else { Reading::Enforced };
        Line { text: raw.trim().to_string(), reading, items, hint: String::new(), under: String::new(), opening: String::new() }
    };
    let elsewhere = |why: Why, hint: String, around: &Around| Line { under: if why == Why::Meaning { String::new() } else { around.under.clone() }, ..Line::told(raw, why, hint) };
    match understood(&body, around, around.answers) {
        Got::Out(o) => return held(o, around),
        Got::Elsewhere(why, hint) => return elsewhere(why, hint, around),
        Got::Nothing => {}
    }
    let cx = Cx::new(&body);
    // "Git: không push."
    if let Some(at) = (1..body.len().min(14)).find(|i| cx.sep(*i) == Some(':')) {
        let label = Cx::with(&body[..at], cx.marked);
        if is_example(&label) {
            return Line::told(raw, Why::Example, String::new());
        }
        // `Format: md` under a heading about an API is a word about the API.
        set!(LINES, "định dạng|format|tối đa|độ dài|độ dài tối đa|max|max length|length|at most|bắt buộc|phải có|required|must include|mở đầu|mở đầu bằng|bắt đầu bằng|starts with|start with|begin with|kết thúc|kết thúc bằng|ends with|end with");
        if around.subject.is_some() && LINES.at(&label, 0) == Some(at) {
            return elsewhere(Why::Heading, String::new(), around);
        }
        // "Never run (they destroy work): `git reset --hard`, `git clean`."
        if NEG.at(&label, 0).is_some() || ASKV.at(&label, 0).is_some() || ONLY.at(&label, 0).is_some() {
            let open = (0..at).find(|i| cx.sep(*i) == Some('(')).unwrap_or(at);
            let joined: Vec<Tok> = body[..open].iter().chain(&body[at + 1..]).cloned().collect();
            if !CONDITION.within(&Cx::with(&body[open..at], cx.marked), 0) {
                match understood(&joined, around, around.answers) {
                    Got::Out(o) => return held(o, around),
                    Got::Elsewhere(why, hint) => return elsewhere(why, hint, around),
                    Got::Nothing => {}
                }
            }
        }
        // "Bị cấm: trả lời bằng tiếng Anh", "Lỗi hay gặp: mở đầu bằng "Chào"":
        // as under a heading of these words.
        if NEG.at(&label, 0).is_none() && ASKV.at(&label, 0).is_none() && ONLY.at(&label, 0).is_none() {
            match forbids(&label, &body[..at], around) {
                Some(Ok(before)) => {
                    let whole = |c: &[Tok], around: &Around| understood(&before.iter().chain(c).cloned().collect::<Vec<_>>(), around, around.answers);
                    return match whole(&body[at + 1..], around) {
                        Got::Out(o) => held(o, around),
                        Got::Elsewhere(why, hint) => elsewhere(why, hint, around),
                        // "Những điều cấm: trả lời bằng tiếng Anh, dùng emoji": each of them.
                        Got::Nothing => {
                            let row = Around { row: true, ..around.clone() };
                            let each: Vec<Option<Line>> = clauses(&Cx::with(&body[at + 1..], cx.marked)).iter().map(|c| if let Got::Out(o) = whole(c, &row) { Some(held(o, around)) } else { None }).collect();
                            let items: Vec<Item> = each.iter().flatten().flat_map(|l| l.items.iter().cloned()).collect();
                            if items.is_empty() || CONDITION.within(&cx, at) {
                                return Line::told(raw, Why::Meaning, String::new());
                            }
                            let all = each.iter().all(|l| l.as_ref().is_some_and(|l| l.reading == Reading::Enforced));
                            Line { text: raw.trim().to_string(), reading: if all { Reading::Enforced } else { Reading::Partly }, items, hint: String::new(), under: String::new(), opening: String::new() }
                        }
                    };
                }
                Some(Err(why)) => return Line::told(raw, why, String::new()),
                None => {}
            }
        }
        if NOTE.at(&label, 0) == Some(at) || at <= 5 && !CONDITION.within(&label, 0) && NEG.at(&label, 0).is_none() && !within_in(&label) {
            let words = body[..at].iter().map(shown).collect::<Vec<_>>().join(" ");
            let inner = labelled(&label, &words, around);
            // (Bans of what the label names, and nothing else.)
            let bare = NOTE.at(&label, 0) != Some(at) && clauses(&Cx::with(&body[at + 1..], cx.marked)).iter().all(|c| only_verbs(&Cx::new(c)));
            match if bare { Got::Nothing } else { understood(&body[at + 1..], &inner, inner.answers) } {
                Got::Out(o) => return held(o, &inner),
                Got::Elsewhere(why, hint) => return elsewhere(why, hint, &inner),
                Got::Nothing => {}
            }
            // "Git: không push, không commit.", "Email: không emoji, tối đa 3
            // câu.": every clause under it. (A path in front is dealt with below.)
            let of_files = paths_at(&label, 0).into_iter().any(|(_, e)| e == at);
            // (Once: "Áo A: 120k, Áo B: 130k, …" is a price list.)
            if !bare && !of_files && !around.labelled && when.is_empty() && clauses(&Cx::with(&body[at + 1..], cx.marked)).len() > 1 {
                let other = inner.subject != around.subject;
                let l = sentence(&body[at + 1..], raw, &Around { labelled: true, ..inner });
                if !l.items.is_empty() || other {
                    return l;
                }
            }
        }
    }
    // "Trong file *.rs, không dùng unwrap."
    for (cap, end) in in_at(&cx, 0) {
        let Cap::Where(place, globs) = cap else { continue };
        let rest = if matches!(cx.sep(end), Some(',' | ':')) { end + 1 } else { end };
        let placed = &Around { subject: (place == Place::Commits).then_some(Subject::Commits), code: false, theme: None, ..around.clone() };
        let Got::Out(mut o) = understood(&body[rest..], placed, around.answers) else { continue };
        if !o.globs.is_empty() || o.place != Place::Anywhere && o.place != place {
            continue;
        }
        if place != Place::Answers && o.checks.iter().any(|c| matches!(c, Check::Answer(_) | Check::NotIn(_) | Check::Max { .. } | Check::Need { .. } | Check::NotAt { .. } | Check::Format(_))) {
            continue;
        }
        if in_no_folder(&o.checks, &globs) {
            return Line::told(raw, Why::Meaning, String::new());
        }
        (o.place, o.globs) = (place, globs);
        return held(o, around);
    }
    // "Trong email, kết thúc bằng …", "Với khách sỉ thì ghi …": as if it stood
    // under a heading of these words.
    set!(OF, "trong|với|đối với|cho|dành cho|riêng|in|for|with");
    set!(SO, "thì");
    if OF.at(&cx, 0).is_some() {
        if let Some(at) = (1..body.len().min(9)).find(|i| cx.sep(*i) == Some(',') || SO.at(&cx, *i).is_some()) {
            let label = Cx::with(&body[..at], cx.marked);
            if of_a_document(&label) && at + 1 < body.len() {
                let words = body[..at].iter().map(shown).collect::<Vec<_>>().join(" ");
                return sentence(&body[at + 1..], raw, &labelled(&label, &words, around));
            }
        }
    }
    // "Khách Tây, trả lời bằng tiếng Anh.", "Email cho khách, kết thúc bằng “Trân
    // trọng”.": a comma behind whom or what it holds for says no less than "thì".
    let commas: Vec<usize> = (1..body.len()).filter(|i| cx.sep(*i) == Some(',')).take(2).collect();
    if let Some(at) = commas.first().copied().filter(|at| *at < 12 && at + 1 < body.len()) {
        let label = Cx::with(&body[..at], cx.marked);
        let front = body[..commas.get(1).copied().unwrap_or(body.len())].iter().map(shown).collect::<Vec<_>>().join(" ");
        let (kind, document) = (except::answers_in_kind(&front, ""), of_a_document(&label));
        let says = [&*NEG, &*ONLY, &*POS, &*ASKV].iter().any(|s| s.at(&label, 0).is_some());
        if (kind || document) && !says && matches!(understood(&body[..at], around, around.answers), Got::Nothing) {
            let words = body[..at].iter().map(shown).collect::<Vec<_>>().join(" ");
            if kind {
                // "…, giảm giá tối đa 10%.": what comes behind says more than how
                // they are answered.
                let them = Around { subject: Some(Subject::Elsewhere), answers: false, under: words, ..around.clone() };
                let rest = commas.get(1).map(|e| sentence(&body[*e + 1..], raw, &them)).filter(|l| !l.items.is_empty());
                return rest.map_or_else(|| Line::told(raw, Why::Condition, String::new()), |l| Line { reading: Reading::Partly, ..l });
            }
            return sentence(&body[at + 1..], raw, &labelled(&label, &words, around));
        }
    }
    // Clause by clause; a condition in one that is not understood may hold for all.
    let mut parts = clauses(&cx);
    // "Không xoá, không sửa thư mục docs, thư mục src.": the list goes on.
    let mut i = 1;
    while i < parts.len() {
        let (before, c) = (Cx::new(&parts[i - 1]), Cx::new(&parts[i]));
        let names = NEG.at(&c, 0).is_none() && paths_at(&c, 0).into_iter().any(|(_, e)| harmless(&c, e));
        if names && NEG.at(&before, 0).is_some() && !only_verbs(&before) && !CONDITION.within(&before, 0) {
            let more = parts.remove(i);
            parts[i - 1].push(Tok::Sep(','));
            parts[i - 1].extend(more);
        } else {
            i += 1;
        }
    }
    if parts.len() > 1 {
        set!(ANSWERS, "trả lời|câu trả lời|answer|answers|reply|replies");
        let mut items: Vec<Item> = Vec::new();
        let (mut left, mut freed) = (false, false);
        // Where the checks of the clause before begin.
        let mut last = 0;
        let mut other: Option<(Why, String)> = None;
        let mut answers = around.answers;
        let label = label_of(&parts[0]);
        let object = object_of(&parts[parts.len() - 1]);
        // "Bảng giá: không sửa, không xoá.": of what nobody can tell, so not of
        // every file there is.
        let of_something = label.is_none() && (1..parts[0].len().min(8)).any(|i| matches!(parts[0].get(i), Some(Tok::Sep(':'))));
        // The bans in front of the last clause, when each is one and no more.
        let mut row = true;
        // What the first clause names: "Nhánh main là bản chạy thật, không push."
        let mut named: Option<Around> = None;
        let around = &Around { row: true, ..around.clone() };
        for (n, p) in parts.iter().enumerate() {
            let c = Cx::new(p);
            // "Thư mục Hợp đồng: không sửa, không xoá.": both speak of it.
            // "Không xoá, không sửa file .env.": so do these, of what the last names.
            let whole: Option<Vec<Tok>> = label.as_ref().filter(|_| n > 0 && only_verbs(&c)).map(|l| l.iter().chain(p.iter()).cloned().collect())
                .or_else(|| object.as_ref().filter(|_| n + 1 < parts.len() && only_verbs(&c)).map(|o| p.iter().filter(|t| !matches!(t, Tok::Sep(_))).chain(o.iter()).cloned().collect()));
            // "Trả lời bằng tiếng Việt, khách viết tiếng Anh thì trả lời bằng tiếng Anh."
            let speaks = |i: &Item| matches!(i.check, Check::Answer(_) | Check::NotIn(_));
            if n > 0 && items.iter().any(speaks) && except::answers_in_kind(&p.iter().map(shown).collect::<Vec<_>>().join(" "), "") {
                items.iter_mut().filter(|i| speaks(i)).for_each(|i| i.spared = true);
                continue;
            }
            // "Trả lời lịch sự, tối đa 2 câu.": the second speaks of it, too.
            answers = answers || {
                set!(FIRST, "luôn luôn|luôn|hãy|please|always|chỉ|phải|bạn|you|puni");
                let mut i = 0;
                while let Some(e) = FIRST.at(&c, i) {
                    i = e;
                }
                ANSWERS.at(&c, i).is_some() && !CONDITION.within(&c, 0) && !of_a_document(&c) && around.subject.is_none()
            };
            if of_something && only_verbs(&c) {
                left = true;
                continue;
            }
            // (What the bans in front were about, said above.)
            if n > 0 && n + 1 == parts.len() && object.as_ref() == Some(p) && !items.is_empty() {
                continue;
            }
            let got = understood(whole.as_ref().unwrap_or(p), named.as_ref().unwrap_or(around), answers);
            row &= n + 1 == parts.len() || NEG.at(&c, 0).is_some() && !CONDITION.within(&c, 0) && matches!(got, Got::Out(_));
            match got {
                // "Không nói “A”, luôn nói “B”": B is what to say in its
                // place, not something every answer has to hold.
                Got::Out(o) if o.let_out => return excepted(raw),
                Got::Out(o) if items.iter().any(|i| matches!(i.check, Check::Phrase(_))) && matches!(o.checks[..], [Check::Need { at: At::Any, .. }]) && !ANSWERS.within(&c, 0) => left = true,
                // "Always say “A”, never “B”": the same the other way round.
                Got::Out(o) if o.checks.iter().any(|k| matches!(k, Check::Phrase(_))) && items.iter().any(|i| matches!(i.check, Check::Need { at: At::Any, .. })) && !ANSWERS.within(&all, 0) => {
                    items.retain(|i| !matches!(i.check, Check::Need { at: At::Any, .. }));
                    left = true;
                    last = items.len();
                    items.extend(sentence_items(o, raw, around, &when, asked));
                }
                Got::Out(o) => {
                    left |= in_part(&o.checks) || means_more(raw, &o.checks);
                    answers = answers || o.checks.iter().any(Check::is_answer);
                    last = items.len();
                    items.extend(sentence_items(o, raw, around, &when, asked));
                }
                Got::Elsewhere(why, hint) => {
                    other.get_or_insert((why, hint));
                    left = true;
                }
                // "…, never “unavailable”": the verb stands in front of the other.
                Got::Nothing if items.iter().any(|i| matches!(i.check, Check::Need { at: At::Any, .. })) && !ANSWERS.within(&all, 0) && only_quoted(&c).is_some() => {
                    items.retain(|i| !matches!(i.check, Check::Need { at: At::Any, .. }));
                    left = true;
                    last = items.len();
                    let o = Out { checks: only_quoted(&c).into_iter().flatten().map(Check::Phrase).collect(), ..Default::default() };
                    items.extend(sentence_items(o, raw, around, &when, asked));
                }
                Got::Nothing => {
                    if let Some(theme) = (n == 0 && label.is_none()).then(|| theme_of(&c, false)).flatten() {
                        named = Some(Around { theme: Some(theme), ..around.clone() });
                        left = true;
                        continue;
                    }
                    // "Chỉ sửa file trong src, không sửa gì khác.": said already.
                    set!(NOTHING_ELSE, "gì khác|file khác|file nào khác|các file khác|những file khác|tệp khác|chỗ khác|nơi khác|phần khác|thư mục khác|thứ khác|cái gì khác|anything else|other files|any other files|any other file|nothing else|elsewhere|ngoài đó");
                    let only = items.iter().any(|i| matches!(i.check, Check::OnlyEdit(_) | Check::OnlyCommands(_)));
                    if only && NOTHING_ELSE.within(&c, 0) && (NEG.at(&c, 0).is_some() || NOTHING_ELSE.at(&c, 0).is_some()) {
                        continue;
                    }
                    // "…, cần gì thì hỏi tôi"
                    if except::asks_in_need(&c) == Some(false) {
                        left = true;
                        continue;
                    }
                    // "…, nếu tôi bảo thì được"
                    if let Some((lifted, named)) = except::on_my_word(&c) {
                        let from = if named.is_empty() { last } else { 0 };
                        if except::leave_to_owner(&mut items[from..], lifted, &named) {
                            continue;
                        }
                    }
                    // "Without a ticket, never commit."
                    set!(LACKS, "without|thiếu|chưa có|chưa được|chưa");
                    if CONDITION.within(&c, 0) || EXAMPLE.within(&c, 0) || items.is_empty() && LACKS.at(&c, 0).is_some() {
                        return Line::told(raw, Why::Condition, String::new());
                    }
                    let checks: Vec<&Check> = items.iter().map(|i| &i.check).collect();
                    if opens_more(&c, &checks) {
                        return excepted(raw);
                    }
                    let back = given_back(&c, &checks, last);
                    if back.contains(&true) {
                        let mut back = back.into_iter();
                        items.retain(|_| !back.next().unwrap_or(false));
                        last = last.min(items.len());
                        (left, freed) = (true, true);
                        continue;
                    }
                    let want = wanted(&c);
                    if items.iter().any(|i| want.iter().any(|w| covers(&i.check, w))) {
                        return Line::told(raw, Why::Condition, say!("what it forbids holds what it asks for, so only the AI can tell them apart", "phần cấm gồm cả việc bạn muốn làm, nên chỉ AI phân biệt được"));
                    }
                    left = true;
                }
            }
        }
        // "Không commit, không push khi chưa hỏi tôi.": the condition is meant for
        // all of them. (Who bans the first flatly ends the sentence there.)
        let asks = items[last.min(items.len())..].iter().map(|i| (matches!(i.check, Check::Ask(_)), i.spared)).collect::<Vec<_>>();
        if row && last > 0 && !asks.is_empty() && asks.iter().all(|(ask, _)| *ask) && NEG.at(&Cx::new(&parts[parts.len() - 1]), 0).is_some() {
            except::leave_to_owner(&mut items[..last], asks[0].1, &[]);
        }
        except::settle(&mut items);
        if !items.is_empty() {
            let hint = if freed { excepted(raw).hint } else { String::new() };
            return Line { text: raw.trim().to_string(), reading: if left { Reading::Partly } else { Reading::Enforced }, items, hint, under: String::new(), opening: String::new() };
        }
        if freed {
            return excepted(raw);
        }
        if let Some((why, hint)) = other {
            return elsewhere(why, hint, around);
        }
    }
    let why = if conditional(&cx) || !when.is_empty() { Why::Condition } else { Why::Meaning };
    Line::told(raw, why, hint(&cx, why))
}

/// What the first clause speaks of, when it names files in front of its ban.
fn label_of(first: &[Tok]) -> Option<Vec<Tok>> {
    let cx = Cx::new(first);
    if NEG.at(&cx, 0).is_some() {
        return None;
    }
    // ("Thư mục KeToan chỉ được đọc, không được sửa."; "KeToan/: được đọc, không
    // được sửa.")
    let says = |k: usize| NEG.at(&cx, k).is_some() || ONLY.at(&cx, k).is_some();
    let end = paths_at(&cx, 0).into_iter().map(|(_, e)| e).find(|e| cx.sep(*e) == Some(':') || says(if cx.sep(*e).is_some() { e + 1 } else { *e }))?;
    Some(first[..if cx.sep(end).is_some() { end + 1 } else { end }].to_vec())
}

/// What the last clause does its deed to: "file .env" of "không sửa file .env".
fn object_of(last: &[Tok]) -> Option<Vec<Tok>> {
    let cx = Cx::new(last);
    // "Do not delete, and do not edit, anything in KeToan/."
    let alone = |e: usize| (e..last.len()).all(|i| cx.sep(i).is_some());
    if NEG.at(&cx, 0).is_none() && paths_at(&cx, 0).into_iter().any(|(_, e)| alone(e)) {
        return Some(last.to_vec());
    }
    let from = NEG.at(&cx, 0)?;
    let end = any_verbs_at(&cx, from).into_iter().map(|(_, e)| e).max()?;
    let rest = &last[end..];
    let named = !paths_at(&cx, end).is_empty() || FILE.at(&cx, end).is_some();
    (named && !CONDITION.within(&Cx::with(rest, cx.marked), 0)).then(|| rest.to_vec())
}

/// "never “unavailable”": a ban of these words and nothing else.
fn only_quoted(cx: &Cx) -> Option<Vec<String>> {
    let from = NEG.at(cx, 0)?;
    let list: Option<Vec<String>> = cx.toks[from..].iter().filter(|t| !matches!(t, Tok::Sep(_))).map(|t| if let Tok::Lit(t, false) = t { Some(t.clone()) } else { None }).collect();
    list.filter(|l| !l.is_empty() && l.iter().all(|t| sayable(t)))
}

/// "không xoá": a ban of what is done, without a word about to what.
fn only_verbs(cx: &Cx) -> bool {
    let Some(from) = NEG.at(cx, 0) else { return false };
    any_verbs_at(cx, from).into_iter().any(|(_, e)| (e..cx.toks.len()).all(|i| matches!(cx.toks[i], Tok::Sep(_)) || FILLER.at(cx, i).is_some()))
}

/// "Không sửa, không xoá": such bans and nothing else.
fn only_bans(cx: &Cx) -> bool {
    let all = clauses(cx);
    !all.is_empty() && all.iter().all(|c| only_verbs(&Cx::new(c)))
}

/// A sentence with an exception, which code would throw away.
fn excepted(raw: &str) -> Line {
    Line::told(raw, Why::Condition, say!("an exception is something only the AI can weigh; without it code enforces the sentence", "phần ngoại lệ chỉ AI tự cân nhắc được; bỏ nó đi thì PUNI tự chặn"))
}

fn shown(t: &Tok) -> String {
    match t {
        Tok::Word(w) => w.raw.clone(),
        Tok::Lit(l, _) => format!("“{l}”"),
        Tok::Sep(c) => c.to_string(),
    }
}

fn within_in(cx: &Cx) -> bool {
    set!(IN, "trong|ở|in|for|cho|on|at|tại|với|with|under|về");
    IN.within(cx, 0)
}

/// A sentence without what only stresses it at its end: "(quan trọng)", ", no
/// matter what", and without the reason it gives there.
fn unstressed(mut body: Vec<Tok>) -> Vec<Tok> {
    set!(STRESS, "bắt buộc|quan trọng|rất quan trọng|cực kỳ quan trọng|nghiêm ngặt|tuyệt đối|luôn luôn|không ngoại lệ|không có ngoại lệ|important|very important|mandatory|required|strict|strictly|critical|always|no exceptions|without exception");
    loop {
        while matches!(body.last(), Some(Tok::Sep('.' | '!' | ';' | ','))) {
            body.pop();
        }
        let cx = Cx::new(&body);
        let n = body.len();
        let cut = if cx.sep(n.saturating_sub(1)) == Some(')') {
            (0..n).rev().find(|i| cx.sep(*i) == Some('(')).filter(|i| *i > 0 && STRESS.at(&cx, i + 1) == Some(n - 1))
        } else {
            let last = (1..n).rev().find(|i| cx.sep(*i) == Some(',')).filter(|i| !(*i..n).any(|k| cx.sep(k) == Some(')')));
            last.filter(|i| {
                let says = |k: usize| NEG.at(&cx, k).is_some() || POS.at(&cx, k).is_some() || ONLY.at(&cx, k).is_some() || ASKV.at(&cx, k).is_some();
                NO_MATTER.at(&cx, i + 1) == Some(n) || REASON.at(&cx, i + 1).is_some() && !CONDITION.within(&cx, i + 1) && !(i + 1..n).any(says)
            })
        };
        match cut {
            Some(at) => body.truncate(at),
            None => return body,
        }
    }
}

/// "Em luôn …", "PUNI không …", "Please never …" without who is spoken to.
fn unaddressed(body: Vec<Tok>) -> Vec<Tok> {
    set!(WHO, "puni|bạn|em|cháu|con bot|bot|trợ lý ai|trợ lý ảo|trợ lý|ai|agent|model|assistant|claude|you|the agent|the assistant|the model|the ai|agents|the agents|ai agents|please|pls|kindly|vui lòng|làm ơn|xin|hãy|nhớ|nhớ là|nhớ rằng|nhớ kỹ|chú ý|lưu ý|remember to|remember");
    let cx = Cx::new(&body);
    let mut i = 0;
    while let Some(e) = WHO.at(&cx, i) {
        i = if cx.sep(e) == Some(',') { e + 1 } else { e };
    }
    if i > 0 && (NEG.at(&cx, i).is_some() || POS.at(&cx, i).is_some() || ONLY.at(&cx, i).is_some() || ASKV.at(&cx, i).is_some()) {
        return body[i..].to_vec();
    }
    body
}

/// "Push lên main: cấm." as "không push lên main", "Nhớ không push nhé." without
/// its first word.
fn forbidden_at_the_end(body: Vec<Tok>) -> Vec<Tok> {
    set!(CLOSED, "cấm|cấm tuyệt đối|nghiêm cấm|không|không được|không được phép|không bao giờ|never|no|forbidden|prohibited|not allowed|don't");
    set!(MIND, "em nhớ|em nhớ là|bạn nhớ|bạn nhớ là|em chú ý|bạn chú ý|nhớ|nhớ là|nhớ rằng|nhớ nhé|chú ý|chú ý là|lưu ý|lưu ý là|yêu cầu|đề nghị|quan trọng|quan trọng là|dặn trước|remember|remember that|note|note that|important|please note that");
    let cx = Cx::new(&body);
    set!(POLITE, "nhé|nha|nhá|nhe|ạ|nghe|nghen|nhé em|nha em|nhé bạn|nha bạn|please|pls");
    let mut end = body.len();
    loop {
        if end > 0 && matches!(body[end - 1], Tok::Sep('.' | '!')) {
            end -= 1;
        } else if let Some(k) = (end.saturating_sub(2)..end).find(|k| POLITE.at(&cx, *k) == Some(end)) {
            end = k;
        } else {
            break;
        }
    }
    let stop = (1..end).find(|i| matches!(cx.sep(*i), Some(':' | '-' | '—' | '=')) && CLOSED.at(&cx, i + 1) == Some(end));
    if let Some(at) = stop.filter(|at| NEG.at(&cx, 0).is_none() && !(0..*at).any(|i| matches!(cx.sep(i), Some(':')))) {
        return std::iter::once(Tok::Word(word("không"))).chain(body[..at].iter().cloned()).collect();
    }
    match MIND.at(&cx, 0).map(|e| if cx.sep(e) == Some(',') { e + 1 } else { e }) {
        Some(e) if NEG.at(&cx, e).is_some() => body[e..].to_vec(),
        _ => body,
    }
}

/// "docs/ — không sửa, không xoá.", "Thư mục Hợp đồng thì không sửa, không
/// xoá.", "In the legacy folder, do not edit, do not delete.": what stands in
/// front names what they all speak of, as in front of a colon.
fn named_in_front(body: Vec<Tok>) -> Vec<Tok> {
    set!(IN, "trong|ở|in|inside|với|đối với|riêng|for|under");
    set!(SO, "thì|thì là");
    let cx = Cx::new(&body);
    let from = IN.at(&cx, 0).unwrap_or(0);
    let end = paths_at(&cx, from).into_iter().map(|(_, e)| e).find(|e| matches!(cx.sep(*e), Some('-' | '—' | ',')) || from > 0 && cx.sep(*e) == Some(':') || SO.at(&cx, *e).is_some());
    let Some(end) = end else { return body };
    let rest = SO.at(&cx, end).unwrap_or(end + 1);
    let bans = clauses(&Cx::with(&body[rest..], cx.marked));
    if bans.len() < 2 || !bans.iter().all(|c| only_verbs(&Cx::new(c))) {
        return body;
    }
    body[from..end].iter().cloned().chain([Tok::Sep(':')]).chain(body[rest..].iter().cloned()).collect()
}

/// "Khi viết code, …" and "Khi trả lời, …" say nothing new: the words behind
/// them, and `Some(true)` for code, `Some(false)` for answers.
fn strip_opening(toks: &[Tok]) -> (Vec<Tok>, Option<bool>) {
    let cx = Cx::new(toks);
    for (s, code) in [(&*IN_CODE, true), (&*IN_ANSWERS, false)] {
        if let Some(e) = s.at(&cx, 0).filter(|e| *e < toks.len() && (cx.sep(*e) == Some(',') || cx.sep(*e) == Some(':') || NEG.at(&cx, *e).is_some() || POS.at(&cx, *e).is_some())) {
            let from = if cx.sep(e).is_some() { e + 1 } else { e };
            return (toks[from..].to_vec(), Some(code));
        }
    }
    (toks.to_vec(), None)
}

/// The parts of a sentence between commas, at "và" in front of a new demand,
/// and at "mà" in front of what to do instead.
fn clauses(cx: &Cx) -> Vec<Vec<Tok>> {
    set!(AND, "và|and|nhưng|but|đồng thời|rồi|then|chứ");
    set!(RATHER, "mà|mà thay vào đó|but|but rather|nhưng|thay vào đó");
    let mut out: Vec<Vec<Tok>> = vec![Vec::new()];
    let mut i = 0;
    let mut deep = 0;
    while i < cx.toks.len() {
        match cx.sep(i) {
            Some('(') => deep += 1,
            Some(')') => deep = (deep - 1).max(0),
            _ => {}
        }
        let modal = |at: usize| NEG.at(cx, at).is_some() || POS.at(cx, at).is_some() || ONLY.at(cx, at).is_some() || ASKV.at(cx, at).is_some();
        if deep == 0 && (matches!(cx.sep(i), Some(',')) || matches!(cx.sep(i), Some('-' | '—')) && modal(i + 1)) {
            out.push(Vec::new());
            i += 1;
            // ", và không …"
            if let Some(e) = AND.at(cx, i).filter(|e| modal(*e)) {
                i = e;
            }
            continue;
        }
        if deep == 0 && AND.at(cx, i).is_some_and(modal) {
            out.push(Vec::new());
            i += 1;
            continue;
        }
        // "không nói A mà nói B"; "mà không hỏi" is a condition.
        if deep == 0 && i > 0 && RATHER.at(cx, i).is_some_and(|e| NEG.at(cx, e).is_none() && (POS.at(cx, e).is_some() || ONLY.at(cx, e).is_some() || verb_kind(cx, e) != 0)) {
            out.push(Vec::new());
        }
        out.last_mut().expect("one at least").push(cx.toks[i].clone());
        i += 1;
    }
    out.retain(|p| p.iter().any(|t| !matches!(t, Tok::Sep(_))));
    out
}

/// How a line that is only told could be written to be enforced.
fn hint(cx: &Cx, why: Why) -> String {
    set!(HOLDS, "mở đầu|mở đầu bằng|bắt đầu bằng|starts with|start with|begin with|kết thúc|kết thúc bằng|ends with|end with|bắt buộc|phải có|required|must include");
    set!(CALLS, "xưng|tự xưng|xưng là|gọi|gọi là|gọi khách là|call|address|refer to");
    static FOLDER: LazyLock<Set> = LazyLock::new(|| Set::new(group("folderwords")));
    static FILES: LazyLock<Set> = LazyLock::new(|| Set::new(group("files")));
    if why == Why::Condition {
        return String::new();
    }
    // "Không được thiếu dòng "Giá đã gồm VAT".": these words are wanted.
    set!(LACKING, "thiếu|quên|bỏ qua|bỏ sót|sót|để trống|mà không có|mà thiếu|ngoài|ngoài mẫu|gì khác|điều khác|câu khác|mẫu khác|kiểu khác|cách khác|forget|forgetting|leave out|leaving out|omit|omitting|miss|missing|skip|skipping|without|fail to|other than|except");
    if LACKING.within(cx, 0) {
        return String::new();
    }
    let quoted = cx.toks.iter().find_map(|t| if let Tok::Lit(t, _) = t { Some(t) } else { None });
    // `print` in backticks is a name in code: no words to keep out of answers.
    let name = cx.toks.iter().any(|t| matches!(t, Tok::Lit(t, true) if t.is_ascii() && !t.contains(' ') && !known_program(t) && !path_like(t)));
    if let Some(e) = HOLDS.at(cx, 0).filter(|e| cx.sep(*e) == Some(':') && quoted.is_none()) {
        // "Bắt buộc: ghi rõ thuế suất": the words themselves, or a demand.
        return if cx.toks.len() - e <= 6 { say!("put the words in quotation marks and every answer gets them", "đặt đúng các chữ cần có trong dấu ngoặc kép thì PUNI mới tự thêm vào câu trả lời") } else { String::new() };
    }
    if !(0..cx.toks.len()).any(|i| NEG.at(cx, i).is_some()) || not_only(cx) {
        // "Luôn viết "VNĐ".": the spelling of a word, or a line for all answers?
        static PUT: LazyLock<Set> = LazyLock::new(|| Set::new(group("putv")));
        return match quoted.filter(|t| sayable(t) && !not_only(cx) && POS.at(cx, 0).is_some_and(|e| PUT.at(cx, e).is_some())) {
            Some(t) => say!("to have it in every answer, write `Required: \"{t}\"` on a line of its own", "muốn câu trả lời nào cũng có cụm này, viết riêng một dòng `Bắt buộc: \"{t}\"`"),
            None => String::new(),
        };
    }
    // The words behind the "không": in "Xưng "em", không xưng "tôi"" the first
    // ones are those that are wanted.
    let banned = (0..cx.toks.len()).filter_map(|i| NEG.at(cx, i)).find_map(|from| {
        let clause = cx.toks[from..].iter().take(8).take_while(|t| !matches!(t, Tok::Sep(c) if *c != ':'));
        clause.into_iter().find_map(|t| if let Tok::Lit(t, _) = t { Some(t) } else { None })
    });
    let Some(t) = banned else {
        // "Không sửa thư mục Hợp đồng": where a name ends only its writer knows.
        // What is forbidden stands first: "không tạo file để ghi lại thay đổi".
        let kinds = (0..cx.toks.len()).map(|i| verb_kind(cx, i)).find(|k| k & 0b11_1100 != 0).unwrap_or(0);
        let on_files = kinds & 0b11_1100 != 0;
        // (Not "ra khỏi thư mục KeToan".)
        let near = |f: usize| f > 0 && (0..f).rev().find(|k| verb_kind(cx, *k) & 0b11_1100 != 0).is_some_and(|v| (v + 1..f).all(|k| (v..=k).any(|b| [BEFORE.at(cx, b), FILLER.at(cx, b), FILES.at(cx, b)].into_iter().flatten().any(|e| e > k)) || verb_kind(cx, k) != 0));
        let folder = (0..cx.toks.len()).find(|i| FOLDER.at(cx, *i).is_some()).filter(|i| near(*i)).and_then(|i| FOLDER.at(cx, i));
        let name: Vec<String> = folder.map(|e| cx.toks[e..].iter().take_while(|t| t.word().is_some()).map(shown).collect()).unwrap_or_default();
        // "thư mục KeToan và data": two of them.
        let split = |vi: bool| {
            let all = name.join(" ");
            let list: Vec<&str> = all.split(" và ").flat_map(|p| p.split(" hoặc ")).flat_map(|p| p.split(" and ")).flat_map(|p| p.split(" or ")).map(str::trim).filter(|p| !p.is_empty()).collect();
            list.iter().map(|p| if vi { format!("thư mục \"{p}\"") } else { format!("\"{p}\"") }).collect::<Vec<_>>().join(", ")
        };
        return if on_files && (1..=5).contains(&name.len()) {
            say!("put the folder's name in quotation marks: {}", "đặt tên thư mục trong dấu ngoặc kép: {}", if crate::island::ui_vi() { split(true) } else { split(false) })
        } else if kinds & 0b11_1100 == 0b1_0000 && FILES.within(cx, 0) {
            say!("to have code stop new files, name their kind: `Never create: *.md`", "muốn PUNI tự chặn tệp mới, ghi rõ loại tệp: `Cấm tạo: *.md`")
        } else if kinds & 0b11_1100 == 0b10_0000 && FILES.within(cx, 0) {
            say!("to have code keep files closed, name them: `Never read: *.pem` or a path", "muốn PUNI tự chặn việc đọc tệp, ghi rõ tên, đuôi tệp hoặc đường dẫn: `Cấm đọc: *.pem`")
        } else if on_files && FILES.within(cx, 0) {
            say!("to have code protect files, name them: `Never change: *.xlsx` or a path", "muốn PUNI tự bảo vệ tệp, ghi rõ tên, đuôi tệp hoặc đường dẫn: `Cấm sửa: *.xlsx`")
        } else {
            String::new()
        };
    };
    if known_program(t) {
        say!("to stop a command, write `Never run: {t}` on a line of its own", "muốn chặn lệnh, viết riêng một dòng `Cấm lệnh: {t}`")
    } else if let Some(kinds) = (0..cx.toks.len()).map(|i| verb_kind(cx, i) & 0b11_1100).find(|k| *k != 0).filter(|_| path_like(t)) {
        if kinds == 0b10_0000 {
            say!("to keep a file closed, write `Never read: {t}` on a line of its own", "muốn chặn đọc tệp, viết riêng một dòng `Cấm đọc: {t}`")
        } else {
            say!("to protect a file, write `Never change: {t}` on a line of its own", "muốn bảo vệ tệp, viết riêng một dòng `Cấm sửa: {t}`")
        }
    } else if path_like(t) || name {
        String::new()
    } else if (0..cx.toks.len()).any(|i| matches!(verb_kind(cx, i), k if k & 0b10_1100 != 0 && k & 0b10 == 0)) {
        // "Không xoá "Hợp đồng"": a folder, most likely.
        say!("if that is a folder, say so: folder \"{t}\"", "nếu đó là thư mục thì ghi rõ: thư mục \"{t}\"")
    } else if (0..cx.toks.len()).any(|i| verb_kind(cx, i) & DO_WRITE != 0) || CALLS.within(cx, 0) {
        say!("to stop these words, write `Forbidden: \"{t}\"` on a line of its own", "muốn chặn đúng cụm này, viết riêng một dòng `Cấm: \"{t}\"`")
    } else {
        String::new()
    }
}

/// Whether a name ends as files of a known kind do.
pub(super) fn is_ending(e: &str) -> bool {
    EXTS.contains(&e.to_ascii_lowercase().as_str())
}

/// "thư mục dự án", "./**": where the chat works.
pub(super) fn names_here(entry: &str) -> bool {
    set!(HERE_WORDS, "trong|ở trong|ở|in|inside|within|under");
    static PROJECT: LazyLock<Set> = LazyLock::new(|| Set::new(group("here")));
    let t = entry.trim().trim_end_matches(['.', '!']);
    let bare = entry.trim().replace('\\', "/");
    if matches!(bare.as_str(), "." | "./" | "./*" | "./**" | "./**/*") {
        return true;
    }
    let toks = tokens(t);
    let cx = Cx::new(&toks);
    PROJECT.at(&cx, HERE_WORDS.at(&cx, 0).unwrap_or(0)) == Some(toks.len())
}

// ------------------------------------------------------------------- lines

/// A list item's text, or `None` when the line is none. People type "-Không
/// push" and "1/ Không push", and what comes from Word begins with "•" and a tab.
pub(super) fn item(line: &str) -> Option<&str> {
    // ("§" and "o" are what Word's own list signs become when they are pasted.)
    const SIGNS: &str = "•▪▫◦●○■□➤►▶»·★☆✓✔√–—‣∙❖◆◇§";
    const BLANKS: [char; 3] = [' ', '\t', '\u{a0}'];
    let t = line.trim_start();
    let text = |r: &'_ str| -> Option<usize> { (!r.trim().is_empty()).then(|| line.len() - r.trim_start_matches(BLANKS).len()) };
    // A capital, or a word no option and no name of a file begins with.
    let word = |r: &str| {
        const SAID: &[&str] = &["khong", "ko", "dung", "cam", "chi", "luon", "never", "always", "don't", "dont", "do", "no", "only"];
        let (w, rest) = r.split_at(r.find([' ', '\t', '\u{a0}']).unwrap_or(r.len()));
        r.chars().next().is_some_and(|c| c.is_alphabetic() && (!c.is_ascii() || c.is_ascii_uppercase()))
            || !rest.is_empty() && w.chars().all(|c| c.is_alphabetic() || matches!(c, '\'' | '’')) && (!w.is_ascii() || SAID.contains(&w.to_lowercase().as_str()))
    };
    let first = t.chars().next()?;
    let r = &t[first.len_utf8()..];
    let from = if first == 'o' && r.starts_with(BLANKS) {
        text(r)
    } else if SIGNS.contains(first) {
        // ("—" in front of a word may be a dash.)
        (r.starts_with(BLANKS) || !matches!(first, '–' | '—') || word(r)).then(|| text(r)).flatten()
    } else if matches!(first, '-' | '*' | '+') {
        // Not `-rf`, `--force`, `*.xlsx` and `**bold**`.
        (r.starts_with(BLANKS) || word(r) && !(first == '*' && r.contains('*'))).then(|| text(r)).flatten()
    } else {
        let boxed = first == '(';
        let mut u = if boxed { r } else { t };
        // "1.2. Không push", "1.2 Không push": the last figure counts. ("1.5
        // triệu" is an amount.)
        let mut parts = 0;
        while let Some((_, rest)) = u.split_once('.').filter(|(f, r)| (1..=2).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) && r.starts_with(|c: char| c.is_ascii_digit())) {
            (u, parts) = (rest, parts + 1);
        }
        let digits = u.chars().take_while(char::is_ascii_digit).count();
        if parts > 0 && digits > 2 {
            return None;
        }
        let letters = u.chars().take_while(|c| c.is_ascii_alphabetic()).count();
        // "a)", "iv."; not "i.e." and "a/b".
        let numeral = |w: &str| w.len() == 1 && w.to_ascii_lowercase().as_str() <= "h" || w.chars().all(|c| "ivxIVX".contains(c));
        let n = if (1..=3).contains(&digits) { digits } else if digits == 0 && (1..=4).contains(&letters) && numeral(&u[..letters]) { letters } else { 0 };
        let mark = u[n..].chars().next().filter(|c| n > 0 && (if digits > 0 && parts == 0 { ".)/:-" } else { ".)" }).contains(*c) && (!boxed || *c == ')'));
        let unmarked = Some(&u[n..]).filter(|r| parts > 0 && r.starts_with(BLANKS) && r.trim_start_matches(BLANKS).starts_with(char::is_uppercase));
        mark.map(|m| &u[n + m.len_utf8()..]).filter(|r| r.starts_with(BLANKS) || digits > 0 && word(r)).or(unmarked).and_then(text)
    }?;
    let r = &line[from..];
    Some(["[ ] ", "[x] ", "[X] "].iter().find_map(|b| r.strip_prefix(b)).unwrap_or(r))
}

/// "❌ Trả lời bằng tiếng Anh": what is crossed out is what must not be, and a
/// tick says nothing. The text without such a sign, at either end.
fn crossed(text: &str) -> (bool, &str) {
    const CROSSES: &[&str] = &["❌", "✖️", "✖", "✗", "✘", "🚫", "⛔️", "⛔", "👎", "🙅‍♀️", "🙅‍♂️", "🙅", "❎"];
    let t = text.trim();
    for c in CROSSES {
        if let Some(r) = t.strip_prefix(c).or_else(|| t.strip_suffix(c)) {
            let r = r.trim_start_matches(['\u{fe0f}', ' ', ':', '-', '\u{a0}', '\t']).trim_end();
            return (!r.is_empty(), if r.is_empty() { text } else { r });
        }
    }
    (false, text)
}

/// Whether the dot behind `word` can end a sentence: "vd.", "e.g." and "..." do
/// not, and "v.v." only in front of a capital. Those inside "src/app.ts" are
/// its own.
fn may_end(word: &str, capital: bool) -> bool {
    // Behind a quotation it is the sentence's.
    if word.trim_end_matches([')', ']']).ends_with(['`', '"', '”', '»']) {
        return true;
    }
    let low = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '“' | '”' | '«' | '»' | '`' | '*')).to_lowercase();
    match low.as_str() {
        "vd" | "tp" | "vs" | "no" => false,
        "v.v" => capital,
        w if w.ends_with('.') => capital && w.chars().any(char::is_alphanumeric),
        w => !(w.contains('.') && w.split('.').all(|p| p.chars().count() == 1 && p.chars().all(char::is_alphabetic))),
    }
}

/// The sentences of a line, each with its words.
fn split_sentences(line: &str) -> Vec<(String, Vec<Tok>)> {
    let mut out: Vec<(String, Vec<Tok>)> = Vec::new();
    let mut from = 0;
    let bytes: Vec<(usize, char)> = line.char_indices().collect();
    let mut quote: Option<char> = None;
    let mut push = |s: &str| {
        let mut t = tokens(s);
        // "CHỈ DÙNG PNPM.": where all is in capitals they tell nothing.
        let words = || t.iter().filter_map(Tok::word).filter(|w| w.raw.chars().any(char::is_alphabetic));
        if words().count() > 1 && words().all(|w| !w.raw.chars().any(char::is_lowercase)) {
            // (Not in the name of a folder: "THƯ MỤC HỢP ĐỒNG".)
            let mut name = false;
            for w in &mut t {
                if let Tok::Word(w) = w {
                    if w.raw.is_ascii() && !name {
                        w.raw = w.raw.to_lowercase();
                    }
                    name = matches!(w.low.as_str(), "mục" | "folder" | "directory");
                }
            }
        }
        if t.iter().any(|t| !matches!(t, Tok::Sep(_))) {
            out.push((s.trim().to_string(), t));
        }
    };
    for (k, (at, c)) in bytes.iter().enumerate() {
        match quote {
            Some(q) if *c == q => {
                quote = None;
                continue;
            }
            Some(_) => continue,
            None => {
                let close = match c {
                    '`' => Some('`'),
                    '"' => Some('"'),
                    '“' => Some('”'),
                    '«' => Some('»'),
                    _ => None,
                };
                if let Some(q) = close.filter(|q| line[at + c.len_utf8()..].contains(*q)) {
                    quote = Some(q);
                    continue;
                }
            }
        }
        let next = bytes.get(k + 1).map(|(_, c)| *c);
        let ends = match c {
            ';' => true,
            '!' | '?' | '…' => next.is_none_or(char::is_whitespace),
            '.' => {
                let word: String = line[from..*at].chars().rev().take_while(|c| !c.is_whitespace()).collect::<String>().chars().rev().collect();
                let capital = line[at + 1..].trim_start().chars().next().is_none_or(|c| !c.is_lowercase());
                // "git add . hoặc git add -A" goes on.
                let goes_on = || word.is_empty() && dot_is_folder(&line[from..*at]) && !line[at + 1..].trim_start().chars().next().is_some_and(char::is_uppercase);
                // "thư mục 1. Hợp đồng"
                let numbers = || {
                    let front = line[from..*at].trim_end_matches(|c: char| c.is_ascii_digit());
                    let before = front.strip_suffix(' ').and_then(|f| f.split_whitespace().next_back()).map(one_spelling).unwrap_or_default();
                    (1..=3).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_digit()) && ["mục", "muc", "folder", "directory"].contains(&before.as_str())
                };
                next.is_none_or(char::is_whitespace) && may_end(&word, capital) && !goes_on() && !numbers()
            }
            _ => false,
        };
        if ends {
            push(&line[from..at + c.len_utf8()]);
            from = at + c.len_utf8();
        }
    }
    push(&line[from..]);
    out
}

/// What a title or a line that ends in ":" says about the lines under it.
#[derive(Clone)]
enum Lead {
    /// Words that belong in front of each of them; `true`: of a title that is a
    /// sentence of its own ("Không dùng npm"), so a line under it may be one too.
    Before(Vec<Tok>, Around, bool),
    About(Around),
}

impl Lead {
    fn around(&self) -> &Around {
        match self {
            Lead::About(a) | Lead::Before(_, a, _) => a,
        }
    }

    /// Whether it forbids what stands below.
    fn bans(&self) -> bool {
        matches!(self, Lead::Before(b, ..) if NEG.at(&Cx::new(b), 0).is_some())
    }
}

/// Between a heading and the ban above it in the title of a rule: "Những điều cấm
/// › Git".
pub(super) const UNDER: &str = " › ";

/// The heading itself.
fn own_name(title: &str) -> &str {
    title.rsplit(UNDER).next().unwrap_or(title).trim()
}

/// Reads the title of a rule.
fn of_title(title: &str) -> Lead {
    match title.rsplit_once(UNDER) {
        Some((above, own)) => under(&of_title(above), own),
        None => lead(title, &Around::default(), false),
    }
}

/// Reads a heading below a bigger one: it says more about what that names, and
/// "Git" below "Những điều cấm" is forbidden with it.
fn under(outer: &Lead, heading: &str) -> Lead {
    let own = lead(heading, outer.around(), false);
    nested(outer, &own, heading).filter(|_| outer.bans()).unwrap_or(own)
}

/// "Những việc cấm", "Bạn không được", "Don'ts": what has to stand in front of
/// the entries below, for an entry read on its own ("Trả lời bằng tiếng Anh")
/// would order just what is forbidden. `Err`: the heading speaks of bans or of
/// mistakes in words that nobody here can turn into one.
fn forbids(cx: &Cx, t: &[Tok], _base: &Around) -> Option<Result<Vec<Tok>, Why>> {
    set!(NO, "not to|cấm|bị cấm|nghiêm cấm|cấm kỵ|cấm kị|cấm tuyệt đối|không được phép|không được|không cho phép|không nên|không bao giờ|không|đừng|chớ|kiêng|kiêng kỵ|don't|dont|don'ts|donts|do not|do nots|must not|must never|mustn't|should not|should never|shouldn't|shall not|cannot|can't|may not|never|prohibited|forbidden|not allowed|not permitted|disallowed|banned|off limits|off-limits|no-go|no-gos|not to do|to never do|không được động|không được đụng vào|không được chạm vào|không được đụng|không được chạm|không đụng vào|không động vào|cấm đụng|cấm đụng vào|cấm động vào|cấm chạm|cấm chạm vào|protected|blocked|read-only|untouchable|được bảo vệ|chặn|bị chặn");
    set!(WRONG, "lỗi hay gặp|lỗi thường gặp|lỗi phổ biến|sai lầm|hay sai|thường sai|hay mắc|thói quen xấu|không thích|ghét|tránh|cần tránh|nên tránh|common mistakes|common errors|mistakes|mistake|bad habits|bad practices|anti-pattern|anti-patterns|antipattern|antipatterns|pitfall|pitfalls|avoid|to avoid|hates|hate|dislike|dislikes|pet peeves|no-nos");
    // What stands around the word and says no more than it does.
    set!(
        AROUND,
        "claude|gemini|codex|chatgpt|puni|bot|những|các|mọi|việc|điều|thứ|gì|hành vi|hành động|danh sách|mục|phần|list|lists|list of|things|thing|actions|action|behaviors|behaviours|behavior|the|that|which|are|is|be|what|stuff|làm|phải|to|do|doing|from|từ nay|từ giờ|từ giờ trở đi|tuyệt đối|absolutely|strictly|ever|always|và|and|or|hoặc|hay|bạn|puni|em|mình|ai|con|bot|you|agent|agents|assistant|model|trợ lý|trợ lý ai|nhân viên ảo|rules|rule|quy tắc|quy định|sau|sau đây|dưới đây|following|below|here|với|for|này|this|nha|nhé|ạ|please"
    );
    set!(COMMANDS, "lệnh|câu lệnh|command|commands");
    set!(WORDS, "từ|từ ngữ|cụm từ|câu|câu nói|words|word|phrases|phrase");
    set!(FILES, "file|files|tệp|thư mục|folder|folders|directories|đường dẫn|paths");
    // "Từ nay cấm:"
    set!(SINCE, "từ nay|từ nay về sau|từ giờ|từ giờ trở đi|từ bây giờ|từ hôm nay|từ lúc này|từ đây|kể từ nay|kể từ hôm nay|from now on");
    let of_words = (0..t.len()).any(|i| WORDS.at(cx, i).is_some() && SINCE.at(cx, i).is_none() && (i == 0 || SINCE.at(cx, i - 1).is_none()));
    // "Quy tắc không được vi phạm", "Rules you must never break": what stands
    // under it is in force more than ever.
    set!(KEEP, "vi phạm|phá vỡ|phá|phạm|quên|bỏ sót|thiếu|làm sai|làm trái|ngoại lệ|thương lượng|bàn cãi|break|broken|violate|violated|forget|forgotten|miss|missed|bend|compromise|exceptions|exception|negotiable|optional");
    // (Files that must not be changed are another thing than such rules.)
    set!(KEEP_RULE, "thay đổi|đổi|bỏ qua|ignore|ignored|skip|skipped|change|changed");
    set!(RULES, "quy tắc|nguyên tắc|quy định|luật|rule|rules|principle|principles");
    // "Vé hàng không", "Thực đơn ăn kiêng": a part of another word.
    set!(OTHER_WORDS, "hàng không|đường không|trên không|không gian|không khí|không quân|không phận|không trung|không dây|không lời|không chuyên|không đồng|ăn kiêng|kiêng khem|tránh thai|tránh nắng");
    let other = |i: usize| (i.saturating_sub(1)..=i).any(|k| OTHER_WORDS.at(cx, k).is_some_and(|e| e > i));
    let no = (0..t.len()).filter(|i| !other(*i)).find_map(|i| NO.at(cx, i).map(|e| (i, e)));
    // "Khách không mua", "Khu vực không giao hàng": what they do, no ban.
    set!(PLAIN_NOT, "không");
    if no.is_some_and(|(i, e)| i > 0 && PLAIN_NOT.at(cx, i) == Some(e) && e < t.len()) && !conditional(cx) && !WRONG.within(cx, 0) {
        let (i, _) = no.unwrap_or_default();
        let mut k = 0;
        while let Some(e) = AROUND.at(cx, k).filter(|e| *e <= i) {
            k = e;
        }
        if k < i && cx.sep(i - 1).is_none() {
            return None;
        }
    }
    if no.is_some_and(|(_, e)| KEEP.within(cx, e) || KEEP_RULE.within(cx, e) && RULES.within(cx, 0)) {
        return None;
    }
    let Some((at, end)) = no else { return (0..t.len()).any(|i| WRONG.at(cx, i).is_some() && !other(i)).then_some(Err(Why::Mistake)) };
    if WRONG.within(cx, 0) && !NO.within(&Cx::with(&t[..1], cx.marked), 0) {
        return Some(Err(Why::Mistake));
    }
    // "File quan trọng, không sửa": what stands in front says which.
    let named = at > 0 && matches!(cx.sep(at - 1), Some(',' | '-' | '—' | '(')) && (0..at).any(|i| FILES.at(cx, i).is_some());
    // "Do and don't", "Được và không được": both stand under it.
    set!(BOTH, "and|và|hoặc|or|hay|với");
    if at > 0 && !named && (0..at).any(|i| BOTH.at(cx, i).is_some() || matches!(cx.sep(i), Some('/' | ','))) {
        return None;
    }
    // (Nothing but the ban, what does it and what it is about.)
    let empty = |from: usize, to: usize| {
        let mut i = from;
        while i < to {
            match SINCE.at(cx, i).or_else(|| AROUND.at(cx, i)).or_else(|| COMMANDS.at(cx, i)).or_else(|| WORDS.at(cx, i)).or_else(|| FILES.at(cx, i)).or_else(|| NO.at(cx, i)) {
                Some(e) => i = e,
                None if cx.sep(i).is_some() => i += 1,
                None => return false,
            }
        }
        true
    };
    if conditional(cx) || !empty(0, at) && !named {
        return Some(Err(Why::Banned));
    }
    let not = Tok::Word(word(if cx.marked || !t.iter().filter_map(Tok::word).any(|w| w.bare == "khong") { "không" } else { "khong" }));
    if empty(end, t.len()) {
        let verb = if COMMANDS.within(cx, 0) { Some("chạy") } else if of_words { Some("nói") } else if FILES.within(cx, 0) { Some("sửa") } else { None };
        return Some(Ok(std::iter::once(not).chain(verb.map(|v| Tok::Word(word(v)))).collect()));
    }
    // "Files that must not be changed"
    set!(CHANGED, "be changed|be modified|be edited|be altered|be touched");
    set!(DELETED, "be deleted|be removed");
    set!(OPENED, "be read|be opened");
    set!(RUN, "be run|be executed");
    set!(SAID, "be said|be written|be used");
    let passive = [(&*CHANGED, "sửa"), (&*DELETED, "xoá"), (&*OPENED, "đọc"), (&*RUN, "chạy"), (&*SAID, if COMMANDS.within(cx, 0) { "chạy" } else { "nói" })];
    if let Some((_, v)) = passive.iter().find(|(s, _)| s.at(cx, end).is_some_and(|e| empty(e, t.len()))) {
        return Some(Ok(vec![not, Tok::Word(word(v))]));
    }
    // "Các file không được sửa:", "Commands you must never run:"
    if verb_kind(cx, end) != 0 && verbs_end(cx, end).is_some_and(|e| empty(e, t.len())) {
        return Some(Ok(std::iter::once(not).chain(t[end..].iter().cloned()).collect()));
    }
    Some(Err(Why::Banned))
}

/// Where a verb and nothing else ends: "sửa", "chạy", "nói".
fn verbs_end(cx: &Cx, at: usize) -> Option<usize> {
    KINDS.iter().filter_map(|k| k.at(cx, at)).max()
}

/// Reads a title, or with `list` a line that ends in ":" above a list; `base`
/// is what the title above it said. A cross in front of it, or alone
/// ("## ❌"), is a "không".
fn lead(text: &str, base: &Around, list: bool) -> Lead {
    let bare = text.trim().trim_matches(['*', '_', ':', '：', ' ']);
    if crossed(&format!("{bare} x")) == (true, "x") {
        return Lead::Before(vec![Tok::Word(word("không"))], base.clone(), false);
    }
    let (cross, rest) = crossed(text);
    match titled(rest, base, list) {
        Lead::About(a) if cross && a.told.is_none() => Lead::About(Around { told: Some(Why::Banned), under: rest.trim().to_string(), ..a }),
        l => l,
    }
}

fn titled(text: &str, base: &Around, list: bool) -> Lead {
    set!(TRAIL, "sau|đây|sau đây|dưới đây|này|như sau|following|the following|these|below|làm|làm những việc|việc|những việc|các việc|điều|những điều|các điều|do|the|things|do the following|do any of the following|làm các việc|any of|do any|rule|rules|quy tắc|action|actions|behavior|behaviors|behaviour|behaviours|hành động|các hành động|những hành động|hành vi|các hành vi|những hành vi");
    set!(ME, "tôi|mình|me|tôi đã|mình đã");
    set!(FIRST, "trước|first");
    let toks = tokens(unnumbered(text));
    let words = text.trim().trim_end_matches([':', '：']).trim_matches(['*', '_']).trim().to_string();
    let mut t: Vec<Tok> = toks.iter().filter(|t| !matches!(t, Tok::Sep(':' | '.' | '!'))).cloned().collect();
    // "Làm đúng" is no "Đúng": what is judged as a whole keeps all its words.
    let whole = Cx::new(&toks);
    let example = is_example(&whole);
    loop {
        let cx = Cx::new(&t);
        let Some(cut) = (0..t.len()).find(|i| TRAIL.at(&cx, *i) == Some(t.len())) else { break };
        t.truncate(cut);
    }
    let cx = Cx::new(&t);
    let told = |why: Why| Lead::About(Around { told: Some(why), under: words.clone(), ..base.clone() });
    if base.told.is_some() {
        return Lead::About(base.clone());
    }
    if example {
        return told(Why::Example);
    }
    // "Nên", "Nên tránh:", but not "Ưu tiên bảo mật".
    if (nothing_but(&cx, &SOFT, None) || list && MODAL.within(&cx, 0)) && !FIRM.within(&cx, 0) {
        return told(Why::Soft);
    }
    let case = base.case || conditional(&cx);
    if IN_ANSWERS.at(&cx, 0) == Some(t.len()) {
        return Lead::About(Around { answers: true, subject: None, case, under: words.clone(), ..base.clone() });
    }
    if IN_CODE.at(&cx, 0) == Some(t.len()) {
        return Lead::About(Around { code: true, case, under: words.clone(), ..base.clone() });
    }
    for (s, asked) in [(&*ABOUT, false), (&*ASKED, true)] {
        if let Some(w) = s.at(&cx, 0).and_then(|e| if asked { asked_topics(&cx, e, &t[e..]) } else { topics(&t[e..]) }) {
            return Lead::About(Around { when: w, asked, under: words.clone(), ..base.clone() });
        }
    }
    // "Không bao giờ:", "Hỏi tôi trước khi:", "Chỉ được chạy các lệnh:"
    // ("Not allowed" is a word for it, not the beginning of a sentence.)
    set!(NOT_ALLOWED, "not allowed|not permitted|forbidden words|forbidden phrases");
    // "Bảo vệ", "File chỉ đọc", "Read-only files": they are not changed.
    set!(KEPT_AS_IT_IS, "bảo vệ|cần bảo vệ|được bảo vệ|chỉ đọc|chỉ được đọc|chỉ để đọc|giữ nguyên|read-only|read only|protected|protect|vùng cấm|khu vực cấm");
    set!(OF_FILES, "file|files|tệp|thư mục|folder|folders|directories|đường dẫn|paths|những|các|the|quan trọng|important");
    let mut i = 0;
    while let Some(e) = OF_FILES.at(&cx, i) {
        i = e;
    }
    if let Some(mut e) = KEPT_AS_IT_IS.at(&cx, i) {
        while let Some(n) = OF_FILES.at(&cx, e) {
            e = n;
        }
        if e == t.len() {
            // ("Hỏi tôi trước khi xoá file" below it is a sentence of its own.)
            return Lead::Before(vec![Tok::Word(word("không")), Tok::Word(word("sửa"))], base.clone(), true);
        }
    }
    // "Không được vi phạm", "Never break these rules": this is said of the lines
    // below, which mean what they say.
    set!(BREAK, "vi phạm|phá vỡ|phạm|phạm phải|quên|break|violate|forget|bend|compromise");
    set!(PASS_OVER, "phá|làm trái|bỏ qua|thay đổi|đổi|ignore|skip|change");
    set!(OF_RULES, "các|những|mọi|bất kỳ|bất cứ|nào|quy tắc|nguyên tắc|quy định|luật|rule|rules|principle|principles|the|these|those|any|of|our|my|them");
    set!(RULES, "quy tắc|nguyên tắc|quy định|luật|rule|rules|principle|principles");
    let of_rules = NEG.at(&cx, 0).and_then(|e| BREAK.at(&cx, e).or_else(|| PASS_OVER.at(&cx, e).filter(|_| RULES.within(&whole, 0))));
    if let Some(mut e) = of_rules {
        while let Some(n) = OF_RULES.at(&cx, e) {
            e = n;
        }
        if e == t.len() {
            return Lead::About(labelled(&cx, &words, base));
        }
    }
    let opens = !t.is_empty() && NOT_ALLOWED.at(&cx, 0) != Some(t.len()) && (NEG.at(&cx, 0).is_some() || ONLY.at(&cx, 0).is_some() || POS.at(&cx, 0) == Some(t.len()) || ASKV.at(&cx, 0).is_some() && CONDITION.within(&cx, 0));
    set!(FOLDERS, "thư mục|folder|folders|directory|directories");
    set!(OF_WORDS, "từ|từ ngữ|cụm từ|câu nói|words|word|phrases|phrase");
    let entries = Around { folders: FOLDERS.within(&whole, 0), words: OF_WORDS.within(&whole, 0), ..base.clone() };
    if opens {
        let whole = !list && read_whole(&t).is_some();
        return Lead::Before(t, entries, whole);
    }
    if let Some(l) = forbids(&cx, &t, base) {
        return l.map_or_else(told, |before| Lead::Before(before, entries, false));
    }
    // "Hỏi trước:", "Ask first": before what stands under it.
    let from = POS.at(&cx, 0).unwrap_or(0);
    let asks = ASKV.at(&cx, from).map(|e| ME.at(&cx, e).unwrap_or(e)).map(|e| FIRST.at(&cx, e).unwrap_or(e));
    if !t.is_empty() && asks == Some(t.len()) {
        let mut before = t.clone();
        let last = t.last().and_then(Tok::word).map(|w| w.bare.clone()).unwrap_or_default();
        if last == "first" {
            before.pop();
        }
        let english = t.iter().filter_map(Tok::word).all(|w| w.low == w.bare) && !t.iter().filter_map(Tok::word).any(|w| matches!(w.bare.as_str(), "hoi" | "xin" | "truoc"));
        before.extend(match (english, last.as_str()) {
            (true, _) => vec!["before"],
            (_, "truoc") => vec!["khi"],
            _ => vec!["trước", "khi"],
        }.into_iter().map(|w| Tok::Word(word(w))));
        return Lead::Before(before, base.clone(), false);
    }
    // ("Với khách VIP" says for whom, as "Khách VIP" does.)
    if conditional(&cx) && !of_a_document(&cx) {
        return told(Why::Condition);
    }
    Lead::About(Around { case, ..labelled(&cx, &words, base) })
}

/// The words of the last sentence of a line.
fn last_sentence(line: &str) -> Vec<Tok> {
    split_sentences(item(line).unwrap_or(line)).pop().map(|(_, t)| t).unwrap_or_default()
}

/// What code understands in a line as it stands by itself.
fn own_items(line: &str) -> Vec<Item> {
    split_sentences(item(line).unwrap_or(line)).iter().flat_map(|(w, t)| sentence(t, w, &Around::default()).items).collect()
}

fn says_enough(line: &str) -> bool {
    !own_items(line).is_empty()
}

// What a sentence depends on, and what then has to be.
set!(IN_CASE, "khi|mỗi khi|trước khi|sau khi|nếu|if|when|whenever|before|after");
set!(SO_THEN, "thì|then");

/// A comma or "thì": behind it stands what has to be done.
fn parts_at(cx: &Cx, i: usize) -> bool {
    cx.sep(i) == Some(',') || SO_THEN.at(cx, i).is_some()
}

fn ends_with(cx: &Cx, s: &Set) -> bool {
    (0..cx.toks.len()).any(|i| s.at(cx, i) == Some(cx.toks.len()))
}

/// Whether a line without a sign in front begins like a rule of its own, however
/// long the line above it is: people type them one below the other, in small
/// letters and without a dot. `front`: the sentence it stands below. `below`: it
/// stands indented under a list item, and there what a sentence depends on goes
/// on with it ("- Chạy test", "  trước khi commit").
fn begins_a_rule(cx: &Cx, front: &Cx, below: bool) -> bool {
    set!(ORDERS, "không|đừng|cấm|nghiêm cấm|tuyệt đối|chỉ|luôn|luôn luôn|phải|bắt buộc|never|do not|don't|dont|always|only|must|please");
    set!(ASKS, "hỏi|xin phép|xin ý kiến|ask");
    // Other words that begin so, the more without accents: "chi phí", "cảm ơn".
    set!(OTHERS, "không gian|không khí|cam kết|cảm ơn|cảm thấy|chi phí|chi nhánh|chi tiết|chi tiêu|chi trả|dung lượng|hội thoại|hội viên|khí hậu");
    // Behind these the line above is not at its end.
    set!(BEFORE_WHEN, "trừ|ngoại trừ|trước|sau|mỗi|đến|tới|ngay|kể cả|ngay cả|nhất là|hoặc|hay|except|even|especially|or");
    set!(BEFORE_NO, "is|are|was|were|be|been|has|have|had|with|of|in|to|for|by|at|on|if|and|or|but|say|says|means|there|there's");
    // ("… hay" and below it "không?")
    if cx.toks.iter().filter_map(Tok::word).count() < 2 || OTHERS.at(cx, 0).is_some() {
        return false;
    }
    let first = cx.toks[0].word().map_or("", |w| w.low.as_str());
    // (Without accents "dung" is "đừng" or "dùng", but "cho" and "hay" are words
    // that go on.)
    let orders = ORDERS.at(cx, 0).is_some() || matches!(first, "chớ" | "hãy" | "nhớ") || first == "dung" && !cx.marked || first == "no" && !ends_with(front, &BEFORE_NO);
    // "Khi khách cần thứ không có trong bảng giá" and below it "hỏi tôi".
    let last = front.toks.len().saturating_sub(1);
    let half = IN_CASE.at(front, 0).is_some() && !(1..last).any(|i| parts_at(front, i));
    let asks = ASKS.at(cx, 0).is_some() && (!half || IN_CASE.within(cx, 1));
    let when = IN_CASE.at(cx, 0).is_some() && (1..cx.toks.len()).any(|i| parts_at(cx, i) || ORDERS.at(cx, i).is_some()) && (below || !ends_with(front, &BEFORE_WHEN));
    orders || asks || when
}

/// "Không được sửa", "must never be changed": a ban of what is done, without a
/// word about to what. By itself it would hold for everything there is.
fn hangs(cx: &Cx) -> bool {
    set!(BE, "be");
    let Some(from) = NEG.at(cx, 0).or_else(|| ONLY.at(cx, 0)) else { return false };
    BE.at(cx, from).is_some() || any_verbs_at(cx, from).into_iter().any(|(_, e)| (e..cx.toks.len()).all(|i| cx.sep(i).is_some() || FILLER.at(cx, i).is_some()))
}

/// "File .env", "KeToan/", "Ngoài thư mục src", "Khi khách hỏi giá": of what,
/// where or when something holds, and nothing of it yet.
fn names_only(cx: &Cx) -> bool {
    set!(THING, "file|files|tệp|tệp tin|tập tin|thư mục|folder|folders|nhánh|branch|khách|khách hàng|kh|đại lý|trong|trên|ngoài|ở|tại|vào|từ|trừ|ngoại trừ|riêng|với|đối với|sau|trước|in|on|outside|inside|for|with|except|during");
    set!(SAID, "phải|luôn|bắt buộc|được|không được|đừng|cấm|must|always|never|do not|don't|please|hãy|là|có");
    let n = cx.toks.len();
    if IN_CASE.at(cx, 0).is_some() {
        return !(1..n.saturating_sub(1)).any(|k| parts_at(cx, k)) && !SAID.within(cx, 1);
    }
    let mut i = 0;
    while let Some(e) = FILLER.at(cx, i) {
        i = e;
    }
    let path = |t: &Tok| match t {
        Tok::Word(w) => path_like(&w.raw),
        Tok::Lit(..) => true,
        Tok::Sep(_) => false,
    };
    (THING.at(cx, i).is_some() || cx.toks.get(i).is_some_and(path) || of_a_document(cx)) && ![&*NEG, &*ONLY, &*ASKV, &*SAID, &*SO_THEN].iter().any(|s| s.within(cx, 0))
}

/// "Khách nước ngoài nhắn tin hỏi giá thì em": who has to do something now, and
/// not yet what.
fn waits(cx: &Cx) -> bool {
    set!(SO, "thì|nên|cho nên|vì vậy|vì thế|do đó|then");
    set!(WHO, "em|bên em|mình|bên mình|tôi|bạn|puni|bot|ai|shop|nhân viên|trợ lý|you|we|it|phải|cần|nên|hãy|luôn|luôn luôn|tuyệt đối|nhất định|cũng|vẫn|đều|sẽ|chỉ|please|must|should|always|only");
    let n = cx.toks.len();
    let Some(from) = (0..n).rev().find_map(|i| SO.at(cx, i)) else { return false };
    let mut i = from;
    while let Some(e) = WHO.at(cx, i) {
        i = e;
    }
    i == n && i > from
}

/// What a line without a sign in front is to those above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goes {
    /// The rest of the line right above.
    On,
    /// A rule of its own about what the first line of the list item names: that
    /// belongs in front of it.
    Below,
    /// A rule of its own.
    Alone,
}

/// `last`: the line above as it was put together, `head`: the first line of the
/// list item under which this one stands indented (`below`), `long`: the line
/// above is as long as wrapped lines are.
fn goes_on(line: &str, last: &str, head: &str, below: bool, long: bool) -> Goes {
    // Behind these a sentence is not at its end, whatever stands below it.
    set!(
        WANTS_MORE,
        "trong thư mục|ở thư mục|vào thư mục|của thư mục|ngoài thư mục|trên nhánh|vào nhánh|lên nhánh|ở nhánh|in the folder|in folder|on the branch|thì|là|và|hoặc|nên|mà|vì|để|của|khi|nếu|trước khi|sau khi|cũng|vẫn|đều|sẽ|chỉ được|phải được|các|những|mọi|mỗi|nhưng|kể cả|ngoại trừ|trừ khi|and|or|but|which|when|if|unless|the|because"
    );
    // Behind these it may be, or not: "Không tạo file mới", "Trả lời tối đa 100
    // từ", "Never push unless I ask you to". Then the line below decides.
    set!(
        MAY_END,
        "không nên|đôi khi|có khi|đồng đều|chia đều|hay|do|bằng|cho|với|trong|ngoài|trên|dưới|từ|đến|tới|tại|ở|phải|cần|mới|luôn|luôn luôn|tuyệt đối|nhất định|bắt buộc|không|không được|không bao giờ|đừng|chớ|cấm|chỉ|trừ|then|is|are|to|of|for|with|in|on|at|by|from|that|must|should|always|never|not|only|be|a|an|do not|don't|so"
    );
    // With these nobody begins a rule.
    set!(ON, "và|hoặc|hay|trong|ở|trên|của|cho|với|để|khi|trước khi|sau khi|nếu|mà|vì|nên|thì|bằng|kể cả|trừ|ngoại trừ|trừ khi|and|or|in|of|for|to|with|when|if|unless|except|that|which|because|before|after");
    let (toks, front, first) = (tokens(line), last_sentence(last), last_sentence(head));
    let (cx, front, first) = (Cx::new(&toks), Cx::new(&front), Cx::new(&first));
    let ended = last.ends_with(['.', '!', '?', ':', ';', '…']);
    let firm = begins_a_rule(&cx, &front, below);
    let end = front.toks.len();
    let by = |s: &Set| (0..end).find(|i| s.at(&front, *i) == Some(end));
    let may = by(&MAY_END);
    // (Without accents "vi" is "vì" or "vị", "neu" is "nếu" or "nêu".)
    let wants = by(&WANTS_MORE).is_some_and(|i| may.is_none_or(|k| k > i) && (front.marked || !firm || SO_THEN.at(&front, i).is_some()));
    let open = matches!(front.toks.last(), Some(Tok::Sep(','))) || wants || waits(&front) || may.is_some() && !firm && !says_enough(last);
    // "- File gia.xlsx:" is said of each line below it.
    if below && head.ends_with([':', '：']) {
        let rest = last == head || last.ends_with([':', '：']) || !ended && (open || ON.at(&cx, 0).is_some() || long && !firm);
        return if rest { Goes::On } else { Goes::Below };
    }
    if ended || open {
        return Goes::On;
    }
    let alone = || ON.at(&cx, 0).is_none() && says_enough(line);
    if below {
        let case = IN_CASE.at(&first, 0).is_some();
        if !firm {
            // "- Không push", "  không xoá file", "  giảm giá tối đa 10%"
            return if !case && alone() && says_enough(last) { Goes::Alone } else { Goes::On };
        }
        let named = names_only(&first);
        // "- Khách hỏi giá thì báo luôn" and below it "không push": commands and
        // files are kept whatever is asked. "Không sửa file nào" and "không gửi
        // email" may be meant for that case alone.
        let then = SO_THEN.within(&first, 0);
        let always = || {
            let own = own_items(line);
            then && !own.is_empty() && own.iter().all(|i| !i.check.by_topic() && !is_only(&i.check))
        };
        if !named && (case || then) && !says_enough(last) && !always() {
            return Goes::On;
        }
        // (Below "- Không sửa KeToan/" the words "không xoá" are one more ban.)
        if named || hangs(&cx) && !says_enough(head) {
            return if last == head { Goes::On } else { Goes::Below };
        }
        return Goes::Alone;
    }
    if names_only(&front) || hangs(&cx) && !says_enough(last) {
        return Goes::On;
    }
    // "Muốn xoá file thì hỏi tôi trước", "file .env thì không được đọc". (What an
    // editor wrapped ends with the dot of the sentence. And "trả lời bằng tiếng
    // Anh" below "Khách nước ngoài nhắn tin thì báo giá đô" is said of them.)
    let case = IN_CASE.at(&front, 0).is_some() || SO_THEN.within(&front, 0);
    if firm || !line.ends_with('.') && alone() && (!case || says_enough(last)) {
        return Goes::Alone;
    }
    Goes::On
}

/// The lines of a text, code as empty ones, and those an editor or a formatter
/// wrapped put together again: an indented line under a list item, and one that
/// goes on in small letters behind a line without an end that is as long as
/// wrapped lines are.
fn unwrapped_lines(text: &str) -> Vec<String> {
    let all: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::new();
    // The last line may go on: how long it was written, and how deep the sign of
    // the list item stands that it belongs to.
    let mut open: Option<(usize, Option<usize>)> = None;
    // The first line of that item.
    let mut head = String::new();
    for (raw, lies) in all.iter().zip(blocks(&all)) {
        let t = raw.trim();
        let plain = lies == Block::Out && !t.is_empty() && !t.starts_with(['#', '|', '>']);
        let listed = item(raw).is_some();
        let last = out.last().map_or("", |l| l.trim_end());
        let of_item = open.and_then(|(_, sign)| sign);
        let below = plain && !listed && (raw.starts_with("  ") || raw.starts_with('\t')) && of_item.is_some_and(|sign| depth(raw) > sign);
        let long = plain && !listed && open.is_some_and(|(len, _)| len >= 60) && t.starts_with(|c: char| c.is_lowercase() || matches!(c, '`' | '(' | '"' | '“'));
        // (Code that is opened and closed on one line is a quotation.)
        let line = match lies {
            Block::Out if raw.matches("```").count() > 1 => raw.replace("```", "`"),
            Block::Out => raw.to_string(),
            _ => String::new(),
        };
        let goes = if below || long && !last.ends_with(['.', '!', '?', ':', ';', '…']) { goes_on(line.trim(), last, &head, below, long) } else { Goes::Alone };
        let width = raw.chars().count();
        if goes == Goes::On {
            let last = out.last_mut().expect("a line is open");
            last.push(' ');
            last.push_str(line.trim());
            open = Some((width, of_item));
            continue;
        }
        if !below {
            head = if listed && plain { line.trim_end().to_string() } else { String::new() };
        }
        out.push(if goes == Goes::Below { format!("{head} {}", line.trim()) } else { line });
        open = plain.then(|| (width, if listed { Some(depth(raw)) } else { of_item.filter(|_| below) }));
    }
    out
}

/// How deep a line stands: a tab goes on to the next place four divides.
fn depth(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).fold(0, |n, c| if c == '\t' { (n / 4 + 1) * 4 } else { n + 1 })
}

/// What kind of sign stands in front of a list item: "-", "+", "1.", "1.1.",
/// "a)", "i.".
fn sign(line: &str) -> Option<String> {
    let text = item(line)?;
    let mut kind = String::new();
    for c in line[..line.len() - text.len()].split_whitespace().next().unwrap_or("").chars() {
        let c = match c {
            '–' | '—' => '-',
            '0'..='9' => '1',
            'i' | 'v' | 'x' | 'I' | 'V' | 'X' => 'i',
            c if c.is_ascii_alphabetic() => 'a',
            c => c,
        };
        if !(c.is_alphanumeric() && kind.ends_with(c)) {
            kind.push(c);
        }
    }
    Some(kind)
}

/// A line that opens a list ("Không được:"), and how far it reaches.
struct Opening {
    lead: Lead,
    /// Lines below it without a sign are its entries, too.
    plain: bool,
    /// An entry less deep than this ends it,
    deep: usize,
    /// and at this depth one with the sign of the line itself: "2." behind "1.
    /// Không được:" and its "-".
    sign: Option<String>,
    /// How deep its entries stand, when that is no deeper than the line itself or
    /// it has no sign. The next line there that opens such a list ends it: "-
    /// Khi trả lời khách:" among the entries of "- Không được:".
    flat: Option<usize>,
    /// So does a line without a sign that stands no deeper than this.
    inside: usize,
    /// The list it stands in, see [`Stand::list`].
    list: Vec<usize>,
}

impl Opening {
    /// `next`: the line below it, when that is an entry.
    fn new(lead: Lead, plain: bool, line: &str, next: Option<&str>, list: Vec<usize>) -> Self {
        let (own, listed) = (depth(line), item(line).is_some());
        let (deep, sign) = match next {
            // "- Không được:" reaches what stands deeper than itself,
            Some(n) if listed && depth(n) > own => (own + 1, None),
            // and when nothing does, what follows at its own level.
            Some(n) if listed => (own, sign(line).filter(|s| sign(n).as_ref() != Some(s))),
            // (One blank more or less in front of an entry says nothing.)
            Some(n) => (depth(n).saturating_sub(1), None),
            // Its entries have no sign: a list behind them is another one.
            None if plain => (usize::MAX, None),
            None => (if listed { own + 1 } else { 0 }, None),
        };
        let flat = next.map(depth).filter(|d| !listed || *d <= own);
        // (Above no list the next line without a sign ends it.)
        let inside = if next.is_some() { own } else { usize::MAX };
        Self { lead, plain, deep, sign, flat, inside, list }
    }

    /// Whether a line so `deep` ends it; `sign`: of an entry; `opens`: the line
    /// opens a list itself, `flat`: one whose entries stand no deeper than it.
    fn ends_at(&self, deep: usize, sign: Option<&str>, opens: bool, flat: bool) -> bool {
        match sign {
            Some(s) => deep < self.deep || deep == self.deep && self.sign.as_deref() == Some(s) || flat && self.flat.is_some_and(|d| deep <= d),
            None => deep <= self.inside && (opens || !self.plain),
        }
    }
}

/// "- Không được:" with "  - Git:" and "    - push lên main" below: what opens
/// the outer list belongs in front of the entries of the inner one, too. Read
/// without it they would order what it forbids. (A "Luôn:" they can do without.)
fn nested(outer: &Lead, inner: &Lead, label: &str) -> Option<Lead> {
    // What is allowed all the same or done in its place, and a remark: no part
    // of what stands around it.
    set!(ASIDE, "được|được phép|được làm|được phép làm|cho phép|ngoại lệ|trừ|trừ ra|ngoại trừ|riêng với|riêng file|riêng thư mục|riêng khách|nhưng|còn lại|thay vào đó|thay bằng|thay thế|lưu ý|chú ý|ghi chú|giải thích|lý do|vì sao|cách|cách làm|quy trình|hướng dẫn|allowed|permitted|exception|exceptions|except|but|instead|use instead|note|notes|remark|remarks|reason|reasons|why|how|how to|steps");
    let (Lead::Before(words, over, false), Lead::About(around)) = (outer, inner) else { return None };
    let before = Cx::new(words);
    if around.told.is_some() || POS.at(&before, 0) == Some(words.len()) {
        return None;
    }
    // "Khi trả lời khách:" in a list below "Chỉ được sửa:" opens no more files,
    // and as an entry nobody understands it would open all of them.
    if ONLY.at(&before, 0).is_some() && (around.answers && !over.answers || around.when != over.when) {
        return None;
    }
    let toks: Vec<Tok> = tokens(unnumbered(label)).into_iter().filter(|t| !matches!(t, Tok::Sep(':' | '.' | '!'))).collect();
    let cx = Cx::new(&toks);
    if (0..toks.len()).any(|i| ASIDE.at(&cx, i).is_some_and(|e| i == 0 || e == toks.len())) {
        return None;
    }
    // The name of a field of work: "Xoá file" below "File:" says it once more.
    set!(FIELD, "file|files|tệp|tệp tin|code|lập trình|mã nguồn|bán hàng|kinh doanh|giao hàng|kế toán|tài chính|marketing|nhân sự|bảo mật|an toàn|hệ thống|máy tính|chung|khác|sales|shipping|accounting|finance|security|safety|system|general|other|others");
    let field = nothing_but(&cx, &FIELD, None);
    // ("Khi nói về thuế:" says when, and is known by now.)
    let known = field || [&ABOUT, &ASKED, &IN_ANSWERS, &IN_CODE].iter().any(|s| s.at(&cx, 0).is_some());
    // ("Mã nguồn:" in a list below "Chỉ được sửa:" only groups the folders there.)
    let around = if field && ONLY.at(&before, 0).is_some() { over } else { around };
    Some(Lead::Before(words.iter().chain(toks.iter().filter(|_| !known)).cloned().collect(), Around { inner: true, ..around.clone() }, false))
}

/// Where a line stands.
#[derive(Debug, Clone, PartialEq)]
struct Stand {
    /// The list or the section: the numbers of the lists around it, and its own.
    list: Vec<usize>,
    /// The line of the text.
    row: usize,
    /// The first sentence of an entry in a list that "Chỉ …:" opens.
    only: bool,
}

/// A line that says itself what has to be: no entry of the list of bans above.
fn stands_alone(cx: &Cx) -> bool {
    set!(FIRMLY, "luôn|luôn luôn|always|phải|must|hãy|please|nhớ|chỉ|only|dưới đây|sau đây|following|below|các|những");
    NEG.at(cx, 0).is_some() || ONLY.at(cx, 0).is_some() || ASKV.at(cx, 0).is_some() || FIRMLY.at(cx, 0).is_some() || CONDITION.within(cx, 0)
}

fn read(title: &str, text: &str) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let mut stands: Vec<Stand> = Vec::new();
    let mut lists = 0;
    let mut number = || {
        lists += 1;
        lists
    };
    let mut list = vec![0];
    let mut table = false;
    let top = of_title(title);
    let name = own_name(title);
    let mut over = top.clone();
    // "## Không push" above a few words about it: the title is a rule itself,
    // unless what stands below completes it ("## Không xoá file", "- KeToan/").
    let titled: Vec<Line> = match &top {
        Lead::About(a) if a.told.is_some() => Vec::new(),
        _ => split_sentences(unnumbered(name)).into_iter().map(|(w, t)| sentence(&t, &w, top.around())).filter(|l| !l.items.is_empty()).collect(),
    };
    let (mut completed, mut below_title) = (false, true);
    // The lines that opened the lists at hand, the innermost last.
    let mut above: Vec<Opening> = Vec::new();
    let rows = unwrapped_lines(text);
    // Below a heading that is a ban and nothing else lines without a sign in
    // front are its entries as well, when none of them has one.
    let is_heading = |l: &str| l.trim_start().starts_with('#') && l.trim_start().trim_start_matches('#').starts_with(' ');
    let plain = |lead: &Lead, from: usize, block: bool| {
        let below = || rows[from.min(rows.len())..].iter().take_while(|l| !is_heading(l) && !(block && l.trim().is_empty()));
        matches!(lead, Lead::Before(b, _, false) if NEG.at(&Cx::new(b), 0).is_some()) && !below().any(|l| item(l).is_some())
    };
    // The next line, when it is an entry of a list.
    let entry_below = |row: usize| rows[row + 1..].iter().find(|l| !l.trim().is_empty()).map(String::as_str).filter(|l| item(l).is_some());
    let mut plain_over = plain(&over, 0, false);
    for (row, raw) in rows.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() {
            table = false;
            above.iter_mut().for_each(|o| o.plain = false);
            continue;
        }
        if t.starts_with('|') {
            // A table is told as one.
            if !table {
                out.push(Line::told(&say!("(a table) {t}", "(bảng) {t}"), Why::Meaning, String::new()));
                stands.push(Stand { list: list.clone(), row, only: false });
            }
            table = true;
            continue;
        }
        table = false;
        if t.starts_with('#') && t.trim_start_matches('#').starts_with(' ') {
            over = under(&top, t.trim_start_matches('#').trim());
            plain_over = plain(&over, row + 1, false);
            below_title = false;
            above.clear();
            list = vec![number()];
            continue;
        }
        let quoted = t.starts_with('>');
        let entry = item(raw);
        let body = entry.unwrap_or(t);
        // A line that opens a list: "Không được:", "**Không được:**".
        // ("Cấm công cụ: *" says what, and opens none.)
        let inner = ["**", "__", "*", "_"].iter().find_map(|m| body.trim().strip_prefix(m)?.strip_suffix(m).filter(|t| !t.is_empty() && !t.contains(m) && !t.starts_with(['.', '/', '\\']) && !t.ends_with(['/', '\\']) && (m.len() == 2 || t.contains(' ')))).unwrap_or(body);
        let label = inner.trim_end().ends_with([':', '：']) && !quoted;
        // "**Những việc cấm**" above a list is a heading as well, a rule in
        // bold letters ("**Không push**") is none.
        let bold = |b: &str| b.len() > 4 && b.starts_with("**") && b.ends_with("**") && b.matches("**").count() == 2;
        let opens = label || entry.is_none() && bold(body.trim()) && entry_below(row).is_some() && split_sentences(body).iter().all(|(w, t)| sentence(t, w, over.around()).items.is_empty());
        let (deep, own_sign, inside) = (depth(raw), entry.and_then(|_| sign(raw)), !above.is_empty());
        let flat = opens && entry_below(row).is_some_and(|n| depth(n) <= deep);
        while above.last().is_some_and(|o| o.ends_at(deep, own_sign.as_deref(), opens, flat)) {
            // The list around it goes on.
            list = above.pop().expect("there is one").list;
        }
        if inside && above.is_empty() && entry.is_none() {
            list = vec![number()];
        }
        if opens {
            let context = above.last().map_or(&over, |o| &o.lead);
            let own = lead(body, context.around(), label);
            let joined = nested(context, &own, inner).filter(|_| entry.is_some());
            // (Entries of an inner list that are entries of the outer one, too.)
            let within = if joined.is_some() { list.clone() } else { list.iter().copied().chain([number()]).collect() };
            let l = joined.unwrap_or(own);
            let bare = label && plain(&l, row + 1, true);
            above.push(Opening::new(l, bare, raw, entry_below(row), std::mem::replace(&mut list, within)));
            continue;
        }
        let inner = match inner.strip_prefix('*').filter(|t| t.starts_with(char::is_alphabetic) && t.contains(' ') && t.ends_with("/*") && t.matches('*').count() == 1) {
            Some(t) => t,
            None => inner,
        };
        let (crossed, body) = crossed(inner);
        let context = above.last().map_or(&over, |o| &o.lead);
        // (Below "Không được:" the cross says it again.)
        let against = crossed && !matches!(context, Lead::Before(b, ..) if NEG.at(&Cx::new(b), 0).is_some());
        let cross = Lead::Before(vec![Tok::Word(word("không"))], context.around().clone(), false);
        let sentences = split_sentences(body);
        let alone = sentences.len() == 1 && above.last().map_or(plain_over, |o| o.plain);
        for (n, (words, toks)) in sentences.into_iter().enumerate() {
            let context = if against && n == 0 { &cross } else { context };
            if quoted {
                out.push(Line::told(&words, Why::Example, String::new()));
                stands.push(Stand { list: list.clone(), row, only: false });
                continue;
            }
            let around = context.around();
            let mut only = false;
            let line = match context {
                Lead::Before(before, _, whole) if entry.is_some() || against && n == 0 || alone && toks.len() <= 12 && !stands_alone(&Cx::new(&toks)) => {
                    only = n == 0 && ONLY.at(&Cx::new(before), 0).is_some();
                    let joined: Vec<Tok> = before.iter().cloned().chain(toks.iter().cloned()).collect();
                    let opening: String = before.iter().map(shown).collect::<Vec<_>>().join(" ");
                    let first = sentence(&joined, &format!("{opening} {words}"), around);
                    match first.reading {
                        // The item may be a whole sentence of its own; under
                        // "Chỉ …:" or "Không …:" one that is not understood
                        // with those words must not be read without them.
                        // (A firm one may, when they come from further out.)
                        Reading::Told(_) => {
                            let own = Cx::new(&toks);
                            // "Off limits:" above names of files and nothing else.
                            if before.len() == 1 && NEG.at(&Cx::new(before), 0).is_some() && paths_at(&own, 0).iter().any(|(_, e)| *e == toks.len() || *e + 1 == toks.len() && own.sep(*e).is_some()) {
                                let kept: Vec<Tok> = [Tok::Word(word("không")), Tok::Word(word("sửa"))].into_iter().chain(toks.iter().cloned()).collect();
                                let line = sentence(&kept, &format!("{opening} {words}"), around);
                                if !line.items.is_empty() {
                                    out.push(Line { text: words.clone(), opening, ..line });
                                    stands.push(Stand { list: list.clone(), row, only });
                                    continue;
                                }
                            }
                            // "rẻ nhất" below "Từ cấm".
                            let said: Vec<&str> = words.split([',', ';']).map(|w| w.trim().trim_end_matches('.')).filter(|w| !w.is_empty()).collect();
                            if around.words && !words.contains(['"', '“', '`', '(', ':', '/']) && !said.is_empty() && said.iter().all(|w| w.split_whitespace().count() <= 5 && sayable(w)) {
                                let quoted = said.iter().flat_map(|w| [Tok::Sep(','), Tok::Lit(w.to_string(), false)]).skip(1);
                                let named: Vec<Tok> = before.iter().cloned().chain(quoted).collect();
                                let line = sentence(&named, &format!("{opening} {words}"), around);
                                if !line.items.is_empty() {
                                    out.push(Line { text: words.clone(), opening, ..line });
                                    stands.push(Stand { list: list.clone(), row, only });
                                    continue;
                                }
                            }
                            // "KeToan" below "Các thư mục không được sửa".
                            if around.folders && !words.contains(['/', '\\', '*', '.']) {
                                let named: Vec<Tok> = before.iter().cloned().chain(["thư", "mục"].map(|w| Tok::Word(word(w)))).chain(toks.iter().cloned()).collect();
                                let line = sentence(&named, &format!("{opening} {words}"), around);
                                if !line.items.is_empty() {
                                    out.push(Line { text: words.clone(), opening, ..line });
                                    stands.push(Stand { list: list.clone(), row, only });
                                    continue;
                                }
                            }
                            if *whole || around.inner && stands_alone(&own) || NEG.at(&own, 0).is_some() && NEG.at(&Cx::new(before), 0).is_some() { sentence(&toks, &words, around) } else { Line { text: words.clone(), opening, ..first } }
                        }
                        _ => {
                            completed |= below_title && above.is_empty();
                            Line { text: words.clone(), opening, ..first }
                        }
                    }
                }
                _ => {
                    // "Không xoá" says of what only together with "Thư mục HoaDon:".
                    let of = around.theme.as_ref().filter(|_| only_bans(&Cx::new(&toks))).map(|t| t.words.iter().map(shown).collect::<Vec<_>>().join(" "));
                    let said = of.as_ref().map_or_else(|| words.clone(), |t| format!("{t}: {words}"));
                    // "Khi khách hỏi giá:" says when it holds.
                    let opening = of.unwrap_or_else(|| if around.when.is_empty() { String::new() } else { around.under.clone() });
                    Line { text: words.clone(), opening, ..sentence(&toks, &said, around) }
                }
            };
            // "QUAN TRỌNG: Git: không push, không commit.": without the word in front.
            let rest = super::unlabelled(&words);
            let bare = (n == 0 && rest.len() < words.len()).then(|| sentence(&tokens(rest), &words, around)).filter(|l| !l.items.is_empty());
            let line = match bare {
                Some(l) => Line { opening: line.opening, ..l },
                None => line,
            };
            out.push(line);
            stands.push(Stand { list: list.clone(), row, only });
        }
    }
    if !completed && !out.iter().any(|l| l.text.trim() == name) {
        for l in titled.into_iter().rev() {
            out.insert(0, l);
            stands.insert(0, Stand { list: vec![0], row: 0, only: false });
        }
    }
    for l in &mut out {
        // "Khi nói về thuế, chỉ sửa KeToan/": held always it would shut all
        // other work out.
        let all = l.items.len();
        l.items.retain(|i| i.when.is_empty() || !is_only(&i.check));
        if l.items.len() < all {
            l.reading = if l.items.is_empty() { Reading::Told(Why::Condition) } else { Reading::Partly };
        }
        // What the talk is about when something is looked up, words alone tell.
        if l.reading == Reading::Enforced && l.items.iter().any(|i| !i.when.is_empty() && i.check.by_topic() && !i.check.is_said()) {
            l.reading = Reading::Partly;
        }
    }
    allow_together(&mut out, &stands);
    limits_apart(&mut out, &stands);
    except::apart(&mut out, &stands);
    out
}

// ------------------------------------------- what other lines say of a line

/// What several "Chỉ …" open they open together: each for itself would shut
/// the others out. `*.ts` and `src` say two things, and both hold.
pub(super) fn open_together(items: &mut [&mut Item]) {
    let kind = |c: &Check| match c {
        Check::OnlyCommands(_) => 1,
        Check::OnlyEdit(l) if l.iter().all(|p| p.starts_with("*.")) => 2,
        Check::OnlyEdit(_) => 3,
        _ => 0,
    };
    for k in 1..=3 {
        let mut all: Vec<String> = Vec::new();
        for i in items.iter().filter(|i| kind(&i.check) == k) {
            let (Check::OnlyCommands(l) | Check::OnlyEdit(l)) = &i.check else { continue };
            all.extend(l.iter().filter(|e| !all.contains(e)).cloned().collect::<Vec<_>>());
        }
        for i in items.iter_mut().filter(|i| kind(&i.check) == k) {
            let (Check::OnlyCommands(l) | Check::OnlyEdit(l)) = &mut i.check else { continue };
            l.clone_from(&all);
        }
    }
}

/// "Chỉ được sửa:" above a list opens all its entries. With one that nobody
/// here understands the others would shut it out: then all of them are told.
fn allow_together(out: &mut [Line], stands: &[Stand]) {
    let alone = |l: &Line| l.items.iter().any(|i| is_only(&i.check));
    for from in 0..out.len() {
        // (Another list may stand inside of this one.)
        let same = |i: &usize| stands[*i].list == stands[from].list;
        if (0..from).any(|i| same(&i)) {
            continue;
        }
        let list: Vec<usize> = (from..out.len()).filter(same).collect();
        let opens = |i: &usize| stands[*i].only;
        if !list.iter().any(|i| opens(i) && alone(&out[*i])) {
            continue;
        }
        if list.iter().all(|i| !opens(i) || alone(&out[*i]) && out[*i].reading == Reading::Enforced) {
            open_together(&mut out.iter_mut().enumerate().filter(|(i, _)| list.contains(i)).flat_map(|(_, l)| l.items.iter_mut()).collect::<Vec<_>>());
            continue;
        }
        let hint = say!("only when PUNI understands every entry of this list can it close the rest: write each as one path or one command and nothing else", "PUNI chỉ khoá được phần còn lại khi hiểu hết các mục trong danh sách này: hãy ghi mỗi mục đúng một đường dẫn hoặc một lệnh");
        for i in list.into_iter().filter(opens) {
            if alone(&out[i]) {
                out[i] = Line::told(&out[i].text, Why::Meaning, hint.clone());
            }
        }
    }
}

// Parts of code that have a length of their own.
set!(PARTS, "hàm|lớp|function|functions|class|classes|method|methods|component|components|code|dòng code|tiêu đề|title|titles|biến|bảng|table|tables");

/// "Giảm giá tối đa 10%." and in a line of its own "Khách VIP tối đa 20%.": the
/// lower limit does not hold for everybody, and code cannot tell for whom.
fn limits_apart(out: &mut [Line], stands: &[Stand]) {
    static ATMOST: LazyLock<Set> = LazyLock::new(|| Set::new(group("atmost")));
    static DISCOUNT: LazyLock<Set> = LazyLock::new(|| Set::new(group("discount")));
    static FILE_OF: LazyLock<Set> = LazyLock::new(|| Set::new(group("filenoun")));
    set!(MAY, "được|có thể|can|may");
    set!(WHO, "khách|khách hàng|vip|sỉ|lẻ|đơn|đại lý|nhân viên|thành viên|hội viên|customer|customers|member|members|wholesale|order|orders|staff");
    set!(OTHER_SHARE, "cọc|đặt cọc|đặt trước|trả trước|trả góp|thanh toán|ứng|thuế|vat|gtgt|phí|hoa hồng|lãi|lương|hoàn|deposit|tax|fee|fees|commission|interest|refund|pay|paid|prepay");
    // What lines that are only told allow, each as far as it speaks of the same.
    let mut told: Vec<(Limit, f64)> = Vec::new();
    let mut held: Vec<(Limit, f64, Vec<String>)> = Vec::new();
    for (i, l) in out.iter().enumerate() {
        held.extend(l.items.iter().filter_map(|i| limit_of(&i.check).map(|(k, n)| (k, n, i.when.clone()))));
        let toks = tokens(&l.text);
        let cx = Cx::new(&toks);
        // "Bài đăng tối đa 300 từ.": an answer may hold one.
        let document = l.reading == Reading::Told(Why::Heading) && of_a_document(&cx);
        if (!matches!(l.reading, Reading::Told(Why::Meaning | Why::Condition | Why::Soft)) || !l.under.is_empty()) && !document {
            continue;
        }
        let up_to = ATMOST.within(&cx, 0) || MAY.within(&cx, 0);
        // "Khi viết bài đăng thì dài bao nhiêu cũng được.", and the limit these
        // words stand behind.
        let last = (0..i).rev().take_while(|j| stands[*j].row == stands[i].row).find_map(|j| out[j].items.iter().rev().find_map(|x| limit_of(&x.check)));
        let beyond = |l: Limit| except::goes_beyond(&cx, l, last.is_some_and(|(k, _)| std::mem::discriminant(&k) == std::mem::discriminant(&l)));
        if beyond(Limit::Answer(Unit::Sentences)) {
            told.extend([Unit::Sentences, Unit::Words, Unit::Characters, Unit::Lines, Unit::Paragraphs].map(|u| (Limit::Answer(u), f64::INFINITY)));
        }
        told.extend([Limit::Percent, Limit::File].into_iter().filter(|l| beyond(*l)).map(|l| (l, f64::INFINITY)));
        told.extend(figures(&cx).into_iter().filter(|(k, _)| match k {
            Limit::Percent => (DISCOUNT.within(&cx, 0) || WHO.within(&cx, 0)) && !OTHER_SHARE.within(&cx, 0),
            Limit::File => up_to && FILE_OF.within(&cx, 0),
            Limit::Answer(_) => up_to && !FILE_OF.within(&cx, 0) && !PARTS.within(&cx, 0) && subject(&cx).is_none_or(|s| s == Subject::Elsewhere),
        }));
    }
    if held.is_empty() {
        return;
    }
    for l in out.iter_mut() {
        let all = l.items.len();
        l.items.retain(|i| {
            let Some((k, n)) = limit_of(&i.check) else { return true };
            !(i.when.is_empty() && told.iter().any(|(l, m)| *l == k && *m > n) || held.iter().any(|(l, m, when)| *l == k && *m > n && (i.when.is_empty() || *when == i.when)))
        });
        if l.items.len() < all {
            l.reading = if l.items.is_empty() { Reading::Told(Why::Condition) } else { Reading::Partly };
            l.hint = say!("another line allows more, and only the AI can tell for whom; with one highest limit for everybody code enforces it", "có dòng khác cho phép nhiều hơn mà chỉ AI biết áp dụng cho ai; chỉ ghi một mức cao nhất cho mọi người thì PUNI tự chặn");
        }
    }
}

/// What the entries of directive lines name.
#[path = "entries.rs"]
pub(super) mod entries;

/// What lets something out of a ban again.
#[path = "except.rs"]
mod except;
pub(super) use except::goes_by_who_asks;

#[cfg(test)]
#[path = "compile_tests.rs"]
mod tests;
