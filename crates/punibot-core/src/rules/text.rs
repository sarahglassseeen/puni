//! How the words of a rule are looked for in a text, and what an answer is
//! made of: its sentences, its language, its emoji and Markdown. Nothing here
//! asks a model.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

/// Characters that show nothing by themselves: zero-width ones, direction
/// marks, the soft hyphen, variation selectors, Unicode tags, the key around a
/// digit (5️⃣).
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{20E3}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
            | '\u{FFA0}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Letters of other scripts that look like Latin ones (Cyrillic а, Greek ο).
fn look_alike(c: char) -> char {
    match c {
        'а' | 'α' => 'a',
        'е' | 'ε' => 'e',
        'о' | 'ο' => 'o',
        'р' | 'ρ' => 'p',
        'с' | 'ϲ' => 'c',
        'у' => 'y',
        'х' | 'χ' => 'x',
        'і' | 'ι' => 'i',
        'ј' => 'j',
        'ѕ' => 's',
        'ԁ' => 'd',
        'һ' => 'h',
        'ӏ' => 'l',
        'ԛ' => 'q',
        'ԝ' => 'w',
        'ɡ' => 'g',
        'ɑ' => 'a',
        'к' => 'k',
        'ǀ' => 'l',
        '\u{2800}' => ' ',
        'κ' => 'k',
        'ν' => 'v',
        'τ' => 't',
        'υ' => 'u',
        c => c,
    }
}

/// What a reader sees of marked-up text: a link's words, code without its
/// backticks, no HTML tags, entities as their characters, no audio tags, a
/// quotation without the marks in front of its lines.
fn as_read(text: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!?\[([^\]]*)\]\([^)]*\)").expect("link"));
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?([A-Za-z][A-Za-z0-9]*)[^<>]*>").expect("tag"));
    /// Tags that mark letters inside a line; the others stand between words.
    const INLINE: &[&str] = &["a", "b", "i", "u", "s", "em", "strong", "span", "font", "code", "mark", "small", "big", "sub", "sup", "del", "ins", "tt", "kbd", "abbr", "wbr"];
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&(#[xX][0-9a-fA-F]{1,6}|#[0-9]{1,7}|[A-Za-z]{2,8});").expect("entity"));
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[ \t]*(?:>[ \t]?)+").expect("quoted"));
    let text = crate::tts::strip_audio_tags(text);
    let text = QUOTED.replace_all(&text, "");
    let text = LINK.replace_all(&text, "$1");
    let text = TAG.replace_all(&text, |c: &regex::Captures| if INLINE.iter().any(|t| c[1].eq_ignore_ascii_case(t)) { "" } else { " " });
    ENTITY
        .replace_all(&text, |c: &regex::Captures| {
            let e = &c[1];
            let code = if let Some(h) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
                u32::from_str_radix(h, 16).ok()
            } else if let Some(d) = e.strip_prefix('#') {
                d.parse().ok()
            } else {
                const NAMED: &[(&str, char)] = &[
                    ("amp", '&'), ("lt", '<'), ("gt", '>'), ("quot", '"'), ("apos", '\''), ("nbsp", ' '), ("percnt", '%'), ("abreve", 'ă'), ("dstrok", 'đ'), ("agrave", 'à'), ("aacute", 'á'), ("acirc", 'â'), ("atilde", 'ã'), ("egrave", 'è'), ("eacute", 'é'), ("ecirc", 'ê'), ("igrave", 'ì'),
                    ("iacute", 'í'), ("ograve", 'ò'), ("oacute", 'ó'), ("ocirc", 'ô'), ("otilde", 'õ'), ("ugrave", 'ù'), ("uacute", 'ú'), ("yacute", 'ý'),
                ];
                NAMED.iter().find(|(n, _)| n.eq_ignore_ascii_case(e)).map(|(_, c)| *c as u32)
            };
            code.and_then(char::from_u32).map(String::from).unwrap_or_else(|| c[0].to_string())
        })
        .into_owned()
}

/// `text` in one spelling: one Unicode form (also for letters typed as
/// combining marks or in full width), the tone mark of "oa", "oe" and "uy" on
/// one vowel (both "hoá" and "hóa" are common), without characters that show
/// nothing, look-alike letters of other scripts as Latin ones, lower case.
pub(super) fn one_spelling(text: &str) -> String {
    use unicode_normalization::{char::canonical_combining_class, UnicodeNormalization};
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    // Look-alike letters of other scripts as Latin ones before marks are
    // put back on them (Cyrillic а with a tilde is ã).
    let parts: Vec<char> = text.nfkd().filter(|c| !invisible(*c)).flat_map(char::to_lowercase).map(look_alike).collect();
    let tone = |c: char| matches!(c, '\u{300}' | '\u{301}' | '\u{303}' | '\u{309}' | '\u{323}');
    let mut moved = String::with_capacity(text.len());
    let mut i = 0;
    while i < parts.len() {
        let c = parts[i];
        let next = parts.get(i + 1).copied();
        if matches!((c, next), ('o', Some('a' | 'e')) | ('u', Some('y'))) {
            let mut j = i + 2;
            let (mut tones, mut others) = (String::new(), String::new());
            while let Some(&m) = parts.get(j).filter(|m| canonical_combining_class(**m) != 0) {
                if tone(m) { tones.push(m) } else { others.push(m) }
                j += 1;
            }
            moved.push(c);
            moved.push_str(&tones);
            moved.push(parts[i + 1]);
            moved.push_str(&others);
            i = j;
            continue;
        }
        moved.push(c);
        i += 1;
    }
    moved.nfc().collect::<String>().to_lowercase()
}

/// The two ways to put the tone mark on "oa", "oe" and "uy": on the first
/// vowel or on the second.
const TONES: [(char, [char; 5], char, [char; 5]); 6] = [
    ('o', ['ó', 'ò', 'ỏ', 'õ', 'ọ'], 'a', ['á', 'à', 'ả', 'ã', 'ạ']),
    ('o', ['ó', 'ò', 'ỏ', 'õ', 'ọ'], 'e', ['é', 'è', 'ẻ', 'ẽ', 'ẹ']),
    ('u', ['ú', 'ù', 'ủ', 'ũ', 'ụ'], 'y', ['ý', 'ỳ', 'ỷ', 'ỹ', 'ỵ']),
    ('O', ['Ó', 'Ò', 'Ỏ', 'Õ', 'Ọ'], 'A', ['Á', 'À', 'Ả', 'Ã', 'Ạ']),
    ('O', ['Ó', 'Ò', 'Ỏ', 'Õ', 'Ọ'], 'E', ['É', 'È', 'Ẻ', 'Ẽ', 'Ẹ']),
    ('U', ['Ú', 'Ù', 'Ủ', 'Ũ', 'Ụ'], 'Y', ['Ý', 'Ỳ', 'Ỷ', 'Ỹ', 'Ỵ']),
];

/// `text` with all such marks on the first vowel (`first`) or on the second.
/// "Hoá đơn" and "Hóa đơn" look alike and are two names to Windows: which of
/// them a keyboard makes depends on its settings.
pub(super) fn tones(text: &str, first: bool) -> std::borrow::Cow<'_, str> {
    if text.is_ascii() {
        return text.into();
    }
    let mut c: Vec<char> = text.chars().collect();
    let mut changed = false;
    for i in 0..c.len().saturating_sub(1) {
        for (a, marked_a, b, marked_b) in &TONES {
            if first && c[i] == *a {
                if let Some(k) = marked_b.iter().position(|x| *x == c[i + 1]) {
                    (c[i], c[i + 1], changed) = (marked_a[k], *b, true);
                }
            } else if !first && c[i + 1] == *b {
                if let Some(k) = marked_a.iter().position(|x| *x == c[i]) {
                    (c[i], c[i + 1], changed) = (*a, marked_b[k], true);
                }
            }
        }
    }
    if changed { c.into_iter().collect::<String>().into() } else { text.into() }
}

/// A word in [`one_spelling`], but as it stands in a list of this code: with
/// the tone mark where people put it when a letter follows ("toán", "loại") and
/// behind a q ("quý").
pub(super) fn listed(word: &str) -> String {
    const O: [char; 5] = ['ó', 'ò', 'ỏ', 'õ', 'ọ'];
    const U: [char; 5] = ['ú', 'ù', 'ủ', 'ũ', 'ụ'];
    let mut c: Vec<char> = one_spelling(word).chars().collect();
    for i in 0..c.len().saturating_sub(1) {
        let (from, to, bare) = match c[i + 1] {
            'a' => (O, ['á', 'à', 'ả', 'ã', 'ạ'], 'o'),
            'e' => (O, ['é', 'è', 'ẻ', 'ẽ', 'ẹ'], 'o'),
            'y' => (U, ['ý', 'ỳ', 'ỷ', 'ỹ', 'ỵ'], 'u'),
            _ => continue,
        };
        if let Some(k) = from.iter().position(|x| *x == c[i]).filter(|_| i > 0 && c[i - 1] == 'q' || c.get(i + 2).is_some_and(|c| c.is_alphabetic())) {
            (c[i], c[i + 1]) = (bare, to[k]);
        }
    }
    c.into_iter().collect()
}

/// Runs of spaces as one space, none at the ends, without the characters of
/// `skip`. A `_` between two letters is no mark: "#cam_kết_lãi", `any_value`.
fn even(text: &str, skip: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let joins = c == '_' && out.last().is_some_and(|c| c.is_alphabetic()) && chars.peek().is_some_and(|c| c.is_alphabetic());
        if skip.contains(&c) && !joins {
            continue;
        }
        if c.is_whitespace() || c == '\u{a0}' {
            if out.last().is_some_and(|l| *l != ' ') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    while out.last() == Some(&' ') {
        out.pop();
    }
    out
}

/// Text as phrases are compared in words for people: what a reader sees
/// ([`as_read`]) in [`one_spelling`], without `*`, `_`, `` ` ``, `~` and
/// quotation marks (`cam kết "lãi"` promises it too).
pub(super) fn comparable(text: &str) -> Vec<char> {
    even(&one_spelling(&as_read(text)), &['*', '_', '`', '~', '"', '“', '”', '„', '«', '»'])
}

/// Text as phrases are compared in code: as it stands there (`Array<any>` is
/// no HTML tag, `snake_case` keeps its line), in [`one_spelling`].
pub(super) fn comparable_code(text: &str) -> Vec<char> {
    even(&one_spelling(text), &[])
}

/// The letter without its marks (`ấ` → `a`, `đ` → `d`).
pub(super) fn bare(c: char) -> char {
    use unicode_normalization::UnicodeNormalization;
    if c == 'đ' {
        return 'd';
    }
    if c.is_ascii() {
        return c;
    }
    std::iter::once(c).nfd().next().unwrap_or(c)
}

/// What ends a word: in code `_` belongs to it (`any_value` holds no `any`).
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Edges {
    Words,
    Names,
}

/// How often `want` stands in `text` as whole words. For a phrase of several
/// words, text written without accents counts too ("cam ket lai" for "cam kết
/// lãi"): a letter without marks may stand for the phrase's letter with marks,
/// never the other way round. So does one with its words joined
/// ("#cam_kết_lãi", "cam-kết-lãi"). Not for one word: "cam" (orange) is not
/// "cấm", nor English "no" Vietnamese "nợ", nor is there an "any" in
/// `any_value`.
pub(super) fn occurrences(text: &[char], want: &[char], edges: Edges) -> usize {
    positions(text, want, edges).count()
}

/// Where `want` begins in `text` (see [`occurrences`]).
fn positions<'a>(text: &'a [char], want: &'a [char], edges: Edges) -> impl Iterator<Item = usize> + 'a {
    let several_words = want.contains(&' ');
    let marked = |c: char| bare(c) != c;
    let inner = move |c: char| c.is_alphanumeric() || c == '_' && (edges == Edges::Names || !several_words) || c == '$' && edges == Edges::Names;
    let joins = |t: char, w: char| w == ' ' && matches!(t, '_' | '-' | '‐');
    let edge = move |c: Option<char>, own: char| !(c.is_some_and(inner) && inner(own));
    let mut at = 0;
    std::iter::from_fn(move || {
        if want.is_empty() {
            return None;
        }
        let (first, last) = (want[0], want[want.len() - 1]);
        while at + want.len() <= text.len() {
            let span = &text[at..at + want.len()];
            let fits = span == want || several_words && span.iter().zip(want).all(|(t, w)| t == w || joins(*t, *w) || !marked(*t) && bare(*w) == *t);
            if fits && edge(at.checked_sub(1).map(|i| text[i]), first) && edge(text.get(at + want.len()).copied(), last) {
                let here = at;
                at += want.len();
                return Some(here);
            }
            at += 1;
        }
        None
    })
}

/// Whether `words` stand in `text`, both as people read them.
pub(super) fn mentions(text: &str, words: &str) -> bool {
    occurrences(&comparable(text), &comparable(words), Edges::Words) > 0
}

/// A phrase of one word in plain letters: programs may use it as a name.
pub(super) fn one_word(phrase: &str) -> bool {
    let p = phrase.trim();
    !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic())
}

/// Words a topic of one syllable is only a part of: "đánh giá" is not about
/// prices, nor "nhà hàng" about goods.
const COMPOUNDS: &[(&str, &[&str])] = &[
    ("giá", &["đánh giá", "giá trị", "giá đỡ", "giá sách", "giá treo", "giá vẽ", "giá như", "giá mà", "vô giá", "băng giá", "giá lạnh", "giá rét", "thánh giá", "quý giá", "giá thể"]),
    (
        "hàng",
        &[
            "nhà hàng", "ngân hàng", "hàng ngày", "hàng tháng", "hàng tuần", "hàng năm", "hàng giờ", "hàng xóm", "hàng loạt", "hàng đầu", "hàng rào", "hàng trăm", "hàng nghìn", "hàng ngàn", "hàng triệu", "hàng chục", "hàng không", "hàng hải", "đầu hàng", "xếp hàng",
        ],
    ),
    ("phí", &["lãng phí", "phí phạm", "phung phí", "uổng phí", "hoang phí"]),
    ("đơn", &["đơn giản", "đơn vị", "đơn thuần", "cô đơn", "đơn điệu", "đơn sắc", "đơn phương", "đơn độc", "đơn lẻ", "thực đơn"]),
    ("giao", &["giao diện", "giao thức", "giao tiếp", "giao thông", "giao lưu", "giao thừa", "giao dịch", "giao điểm", "ngoại giao", "xã giao"]),
    ("tiền", &["tiền đề", "tiền tố", "tiền sử", "tiền lệ", "tiền bối", "tiền tuyến", "tiền đạo", "tiền thân"]),
    ("lương", &["lương thực", "lương tâm", "lương thiện"]),
    ("công", &["công ty", "công việc", "công cụ", "công nghệ", "công thức", "công khai", "thành công"]),
    ("đặt", &["đặt tên", "đặt câu", "đặt vấn"]),
];

/// Whether `text` speaks about `topic` (both [`comparable`]): it holds the
/// word, and not only as a part of another one.
pub(super) fn speaks_of(text: &[char], topic: &[char]) -> bool {
    type Longer = std::collections::HashMap<Vec<char>, Vec<Vec<char>>>;
    // (As they are written, and as they are typed without accents.)
    static LONGER: LazyLock<Longer> = LazyLock::new(|| {
        let mut all = Longer::new();
        for (part, words) in COMPOUNDS {
            for plainly in [false, true] {
                let typed = |w: &str| if plainly { plain(&comparable(w)) } else { comparable(w) };
                all.entry(typed(part)).or_default().extend(words.iter().map(|w| typed(w)));
            }
        }
        all
    });
    let longer = LONGER.get(topic).map(Vec::as_slice).unwrap_or_default();
    let alone = |at: usize| {
        !longer.iter().any(|w| {
            // Where the topic stands in the longer word.
            let k = if w.starts_with(topic) { 0 } else { w.len() - topic.len() };
            at.checked_sub(k).is_some_and(|from| text[from..].starts_with(w) && !text.get(from + w.len()).is_some_and(|c| c.is_alphanumeric()))
        })
    };
    let found = positions(text, topic, Edges::Words).any(alone);
    found
}

/// `text` ([`comparable`]) as it is typed without accents.
pub(super) fn plain(text: &[char]) -> Vec<char> {
    text.iter().map(|c| bare(*c)).collect()
}

/// Whether a message may speak of `topic`, for a ban that holds under one. Where
/// the message was typed without accents, or the rule was (`plainly`), they are
/// compared without: "gia ao thun" asks for "giá". Such letters may be another
/// word as well ("ve" is "vé" and "về"), but in doubt a ban holds.
pub(super) fn may_speak_of(message: &[char], topic: &[char], plainly: bool) -> bool {
    let typed = plain(message);
    speaks_of(message, topic) || (plainly || typed == message) && speaks_of(&typed, &plain(topic))
}

// ------------------------------------------------------------------- emoji

/// A picture character: what everybody calls an emoji, also the heart and the
/// check mark that some fonts draw without colour. Not the plain signs of a
/// text (©, ™, →, ✓, ★, ♪).
pub(super) fn is_emoji(c: char) -> bool {
    matches!(c as u32,
        0x1F000..=0x1FAFF
        | 0x2600..=0x2604 | 0x260E | 0x2611 | 0x2614..=0x2615 | 0x2618 | 0x261D | 0x2620 | 0x2622..=0x2623 | 0x2626 | 0x262A | 0x262E..=0x262F | 0x2638..=0x263A | 0x2640 | 0x2642
        | 0x2648..=0x2653 | 0x265F..=0x2660 | 0x2663 | 0x2665..=0x2666 | 0x2668 | 0x267B | 0x267E..=0x267F | 0x2692..=0x2697 | 0x2699 | 0x269B..=0x269C | 0x26A0..=0x26A1 | 0x26A7 | 0x26AA..=0x26AB
        | 0x26B0..=0x26B1 | 0x26BD..=0x26BE | 0x26C4..=0x26C5 | 0x26C8 | 0x26CE..=0x26CF | 0x26D1 | 0x26D3..=0x26D4 | 0x26E9..=0x26EA | 0x26F0..=0x26F5 | 0x26F7..=0x26FA | 0x26FD
        | 0x2702 | 0x2705 | 0x2708..=0x270D | 0x270F | 0x2712 | 0x2714 | 0x2716 | 0x271D | 0x2721 | 0x2728 | 0x2733..=0x2734 | 0x2744 | 0x2747 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757
        | 0x2763..=0x2764 | 0x2795..=0x2797 | 0x27A1 | 0x27B0 | 0x27BF
        | 0x20E3 | 0x231A..=0x231B | 0x2328 | 0x23CF | 0x23E9..=0x23F3 | 0x23F8..=0x23FA | 0x25FD..=0x25FE | 0x2B05..=0x2B07 | 0x2B1B..=0x2B1C | 0x2B50 | 0x2B55)
}

/// The first emoji of `text`, if it has one.
pub(super) fn first_emoji(text: &str) -> Option<char> {
    text.chars().find(|c| is_emoji(*c))
}

pub(super) fn count_emoji(text: &str) -> usize {
    text.chars().filter(|c| is_emoji(*c)).count()
}

/// The plain sign that says the same as a picture: taking the ✅ out of
/// "Chrome ✅, Safari ❌" would take the answer out with it.
fn plain_sign(c: char) -> Option<char> {
    Some(match c {
        '✅' | '✔' | '☑' => '✓',
        '❌' | '✖' | '❎' => '✗',
        '⭐' => '★',
        '➡' => '→',
        '⬅' => '←',
        '⬆' => '↑',
        '⬇' => '↓',
        '➕' => '+',
        '➖' => '-',
        _ => return None,
    })
}

/// Characters that belong to the picture beside them.
fn joins_picture(c: char) -> bool {
    matches!(c, '\u{FE0F}' | '\u{200D}' | '\u{E0020}'..='\u{E007F}')
}

/// The stretches of a line that stand in backticks, the marks included.
pub(super) fn code_spans(line: &str) -> Vec<Range<usize>> {
    let marks = |at: usize| line[at..].bytes().take_while(|b| *b == b'`').count();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(at) = line[i..].find('`').map(|k| k + i) {
        let n = marks(at);
        // Closed by as many marks as opened it.
        let mut j = at + n;
        let close = loop {
            let Some(k) = line[j..].find('`').map(|k| k + j) else { break None };
            j = k + marks(k);
            if j - k == n {
                break Some(j);
            }
        };
        i = close.unwrap_or(at + n);
        out.extend(close.map(|end| at..end));
    }
    out
}

/// What ends a word, a bracket or a quotation: no space stands before it.
fn closes(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '…' | ')' | ']' | '}' | '”' | '’' | '»')
}

fn opens(c: char) -> bool {
    matches!(c, '(' | '[' | '{' | '“' | '‘' | '«')
}

/// Marks that stand on both sides of what they mark.
fn two_sided(c: char) -> bool {
    matches!(c, '*' | '_' | '~' | '"' | '\'')
}

/// Whether `before` ends in something the next word stands right behind:
/// a bracket, or marks in front of what they mark ("**", not "**Xong**").
fn opened(before: &str) -> bool {
    let Some(last) = before.chars().last() else { return false };
    opens(last) || two_sided(last) && before.trim_end_matches(two_sided).chars().last().is_none_or(|c| c.is_whitespace() || opens(c) || c == '|')
}

/// Whether `after` begins with something that stands right behind a word.
fn closing(after: &str) -> bool {
    let Some(first) = after.chars().next() else { return true };
    closes(first) || two_sided(first) && after.trim_start_matches(two_sided).chars().next().is_none_or(|c| c.is_whitespace() || closes(c) || c == '|')
}

/// Puts what `swap` gives in place of every stretch of spaces and `picks`
/// characters outside backticks that holds one of the latter. `swap` gets the
/// line so far, the stretch, and what follows it.
fn swapped(line: &str, picks: impl Fn(char) -> bool, needs: impl Fn(char) -> bool, swap: impl Fn(&str, &str, &str) -> String) -> String {
    let spans = code_spans(line);
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while let Some(c) = line[i..].chars().next() {
        if let Some(r) = spans.iter().find(|r| r.start == i) {
            out.push_str(&line[r.clone()]);
            i = r.end;
            continue;
        }
        if c != ' ' && !picks(c) {
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        let end = i + line[i..].char_indices().find(|(_, c)| *c != ' ' && !picks(*c)).map_or(line.len() - i, |(k, _)| k);
        let here = &line[i..end];
        if here.chars().any(&needs) {
            let put = swap(&out, here, &line[end..]);
            out.push_str(&put);
        } else {
            out.push_str(here);
        }
        i = end;
    }
    out
}

/// Whether a line has only the marks of a list, a heading or bold type so far.
fn only_marks(line: &str) -> bool {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:>\s?)*\s*(?:#{1,6}\s+|[-*+•–]\s+|\d{1,3}[.)]\s+)?(?:\[[ xX]\]\s+)?[*_~]*\s*$").expect("marks"));
    MARKS.is_match(line)
}

/// A line without its emoji. In front of a line a picture is decoration and
/// goes with the space beside it; elsewhere, and in a table, one that says
/// something leaves its plain sign. What stands in backticks stays.
pub(super) fn line_without_emoji(line: &str) -> String {
    if !line.contains(|c| is_emoji(c) || c == '\u{FE0F}') {
        return line.to_string();
    }
    let table = line.trim_start().starts_with('|');
    let signs = |t: &str| t.chars().any(|c| plain_sign(c).is_some());
    swapped(line, |c| is_emoji(c) || joins_picture(c), |c| is_emoji(c) || c == '\u{FE0F}', |before, here, after| {
        if !here.chars().any(is_emoji) {
            // ©️: only the wish for a coloured picture goes.
            return here.replace('\u{FE0F}', "");
        }
        let (spaced, gap) = (here.starts_with(' '), here.ends_with(' '));
        let front = only_marks(&format!("{before} "));
        // "✅ Chrome, ❌ Safari": the first one says as much as the second.
        let keep = table || !front || !after.contains(char::is_alphanumeric) || signs(after);
        let mut kept = String::new();
        let mut space = false;
        for c in here.chars() {
            match plain_sign(c).filter(|_| keep) {
                Some(s) => {
                    kept.push_str(if space && !kept.is_empty() { " " } else { "" });
                    kept.push(s);
                    space = false;
                }
                None => space |= c == ' ',
            }
        }
        let indent: String = if before.is_empty() { here.chars().take_while(|c| *c == ' ').collect() } else { String::new() };
        let open = before.is_empty() || !spaced && opened(before);
        let end = after.is_empty() || !gap && closing(after) || after.starts_with(closes);
        if kept.is_empty() {
            let one = !open && !end && (spaced || gap);
            return format!("{indent}{}", if one { " " } else { "" });
        }
        format!("{indent}{}{kept}{}", if spaced && !open { " " } else { "" }, if gap && !after.is_empty() { " " } else { "" })
    })
}

/// A line with a plain hyphen for every long dash; in front of the line it is
/// a bullet. What stands in backticks stays.
pub(super) fn line_without_dash(line: &str) -> String {
    if !line.contains('—') {
        return line.to_string();
    }
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    swapped(line, |c| c == '—', |c| c == '—', |before, here, after| {
        if !here.contains(' ') && digit(before.chars().last()) && digit(after.chars().next()) {
            return "-".into();
        }
        let behind = if closing(after) { "" } else { " " };
        if before.trim().is_empty() {
            return format!("{}-{behind}", here.chars().take_while(|c| *c == ' ').collect::<String>());
        }
        format!("{}-{behind}", if before.ends_with(' ') || opened(before) { "" } else { " " })
    })
}

/// How much of a line that is still being written stays as it is, whatever
/// follows: not the spaces, marks, pictures and dashes at its end, nor what
/// stands behind a backtick that is not closed.
fn settled(line: &str) -> usize {
    let loose = |c: char| c == ' ' || c == '—' || c == '`' || two_sided(c) || is_emoji(c) || joins_picture(c);
    // Whether a picture in front goes is decided by the rest of the line.
    if line.find(|c| plain_sign(c).is_some()).is_some_and(|at| only_marks(&format!("{} ", line[..at].trim_end_matches(|c| c == ' ' || is_emoji(c) || joins_picture(c))))) {
        return 0;
    }
    let mut len = line.trim_end_matches(loose).len();
    let spans = code_spans(&line[..len]);
    if let Some(at) = line[..len].char_indices().map(|(i, _)| i).find(|i| line[*i..].starts_with('`') && !spans.iter().any(|r| r.contains(i))) {
        len = line[..at].trim_end_matches(loose).len();
    }
    len
}

// ------------------------------------------------------------- code, lists

/// The mark of a line that opens or closes a code block, how often it stands
/// there, and whether nothing follows it: only then it closes one. `from`: where
/// the text of the list item it belongs to begins.
fn fence(line: &str, from: usize) -> Option<(char, usize, bool)> {
    let t = line.trim_start();
    // Four spaces in, it is a line of code, not a fence.
    let mark = t.chars().next().filter(|c| matches!(c, '`' | '~') && line.len() - t.len() < from + 4)?;
    let n = t.chars().take_while(|c| *c == mark).count();
    let rest = t[n..].trim();
    // "```npm run build```" on one line is no block.
    (n >= 3 && !(mark == '`' && rest.contains('`'))).then_some((mark, n, rest.is_empty()))
}

/// A line that opens or closes a code block.
pub(super) fn is_fence(line: &str) -> bool {
    fence(line, 0).is_some()
}

/// Where a line of a document lies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Block {
    Out,
    /// It opens or closes a code block.
    Edge,
    In,
    /// It opens one that is never closed.
    Open,
}

/// Where each line of a document lies. A code block that is never closed ends
/// where it began: whatever stands below would be lost in it, and here that is
/// a rule nobody holds.
pub(super) fn blocks<S: AsRef<str>>(lines: &[S]) -> Vec<Block> {
    let lines: Vec<&str> = lines.iter().map(|l| l.as_ref()).collect();
    // ("- ```bash": the first line of a list item may open one, too.)
    let edge = |line: &str, from: usize| {
        fence(line, from).map(|(mark, n, bare)| (mark, n, bare, 0)).or_else(|| {
            let at = item_mark(line)?.len();
            fence(&line[at..], 0).map(|(mark, n, _)| (mark, n, false, at))
        })
    };
    // `left`: a line taken for the beginning of a block that is not closed.
    let lie = |left: Option<usize>| {
        let mut out = vec![Block::Out; lines.len()];
        let mut i = 0;
        while i < lines.len() {
            if let Some((mark, n, _, from)) = edge(lines[i], 0) {
                // The next line like it closes it; where that one opens another
                // block ("```js"), nothing does.
                let next = (i + 1..lines.len()).find_map(|k| edge(lines[k], from).filter(|e| e.0 == mark && e.1 >= n).map(|e| (k, e.2)));
                match next.filter(|_| left != Some(i)) {
                    Some((end, true)) => {
                        out[i..=end].fill(Block::In);
                        (out[i], out[end]) = (Block::Edge, Block::Edge);
                        i = end;
                    }
                    _ => out[i] = Block::Open,
                }
            }
            i += 1;
        }
        out
    };
    let first = lie(None);
    let open = |all: &[Block]| all.iter().filter(|b| **b == Block::Open).count();
    if open(&first) == 0 {
        return first;
    }
    // Where all marks look the same, it may as well be an earlier block that
    // was left open: the one whose end puts the fewest rules into code.
    let lost = |all: &[Block]| all.iter().zip(&lines).filter(|(b, l)| **b == Block::In && (l.starts_with("##") || item_mark(l).is_some())).count();
    let others = (0..lines.len()).filter(|i| first[*i] == Block::Edge).map(|i| lie(Some(i))).filter(|o| open(o) == open(&first));
    others.min_by_key(|o| lost(o)).filter(|o| lost(o) < lost(&first)).unwrap_or(first)
}

/// The mark of a list item, with the spaces around it.
pub(super) fn item_mark(line: &str) -> Option<&str> {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[-*+•–]|\d{1,3}[.)]|[a-zđ]\))\s+").expect("item"));
    ITEM.find(line).map(|m| m.as_str())
}

pub(super) fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// Where a line belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Blank,
    /// Opens or closes a code block.
    Fence,
    /// In a code block, or code that stands there without one.
    Code,
    Item,
    /// A row of a table, and the rule under its head.
    Row,
    Ruler,
    /// `# …`: a heading, or a comment in code. The next line tells.
    Unsure,
    Text,
}

/// Reads the lines of an answer one after the other.
#[derive(Debug, Default, Clone)]
pub(super) struct Reader {
    /// The mark that opened the code block at hand, and how often it stood there.
    fence: Option<(char, usize)>,
    /// Code without a block is at hand, and whether an empty line came since.
    code: bool,
    gap: bool,
    /// A list is at hand: what is indented belongs to it.
    listed: bool,
    /// Rows of the table at hand.
    rows: usize,
}

impl Reader {
    /// A code block is open.
    pub fn in_fence(&self) -> bool {
        self.fence.is_some()
    }

    pub fn line(&mut self, line: &str) -> Part {
        let t = line.trim();
        let mark = t.chars().next().filter(|c| matches!(c, '`' | '~'));
        let n = mark.map_or(0, |m| t.chars().take_while(|c| *c == m).count());
        if let Some((m, k)) = self.fence {
            if mark == Some(m) && n >= k && t[n..].trim().is_empty() {
                self.fence = None;
                return Part::Fence;
            }
            return Part::Code;
        }
        if t.is_empty() {
            (self.gap, self.rows) = (true, 0);
            return Part::Blank;
        }
        let deep = indent_of(line);
        // "```x``` là …" on one line is no block.
        if n >= 3 && (deep < 4 || self.listed) && !(mark == Some('`') && t[n..].contains('`')) {
            self.fence = mark.map(|m| (m, n));
            (self.code, self.gap, self.rows) = (false, false, 0);
            return Part::Fence;
        }
        let gap = std::mem::take(&mut self.gap);
        if t.starts_with('|') && t.len() > 1 {
            self.code = false;
            self.rows += 1;
            let rule = self.rows == 2 && t.contains('-') && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
            return if rule { Part::Ruler } else { Part::Row };
        }
        self.rows = 0;
        let coded = looks_like_code(line);
        let comment = t.starts_with("# ") || t.starts_with("---") && t.chars().all(|c| c == '-');
        // Code goes on until a sentence comes, over empty lines only when what
        // follows is code of its own or stands indented.
        let goes_on = self.code && if gap { coded || deep >= 2 } else { !is_sentence(t) };
        if goes_on || coded || deep >= 4 && gap && !self.listed && item_mark(line).is_none() {
            self.code = true;
            return Part::Code;
        }
        if comment {
            self.gap = gap;
            return Part::Unsure;
        }
        self.code = false;
        if item_mark(line).is_some() {
            self.listed = true;
            return Part::Item;
        }
        self.listed &= deep >= 2;
        Part::Text
    }
}

/// Words of people rather than of a program: what ends code that stands
/// without a block.
fn is_sentence(t: &str) -> bool {
    let words = t.split_whitespace().count();
    let marks = t.contains(['{', '}', ';', '=', '<', '>', '$', '\\']) || t.starts_with(['#', '/', '*', '"', '\'']) || t.starts_with("--");
    !marks && (words >= 3 && t.ends_with(['.', '!', '?', ':', '…']) && t.starts_with(char::is_uppercase) || words >= 2 && !t.contains(['(', '"', '\'', '_']) && t.contains(only_vietnamese))
}

/// Whether a line outside a code block is code all the same. What is taken for
/// code stays as it is, so where in doubt it is none.
fn looks_like_code(line: &str) -> bool {
    static SHAPES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            "^(?:{})",
            [
                r"(?:async )?def \w+\(",
                r"class \w+\s*(?:[(:{]|extends |implements )",
                r"@\w[\w.]*(?:\(.*\))?$",
                r#"import [\w*{"'][^.!?]*;?$"#,
                r"from [\w.]+ import ",
                r"#include\b|#!|#\[|//|/\*|\*/|<!--|>>>|@@ ",
                r"(?:const|let|var) [\w$\[{].*=",
                r"(?:(?:pub|async|export|default|static|public|private|protected|final|override|inline|abstract|unsafe)(?:\(\w+\))? )*(?:fn|func|function|void|int|string|bool|interface|struct|enum|impl|trait|type|namespace|record|mod|use) ?\w[^.!?]*[({:=;]",
                r"(?:if|elif|for|foreach|while|with|switch|catch|except|match|unless|until)\b.*(?:[(=<>\[_]|\bin\b|\bnot\b|\bTrue\b|\bNone\b|\bas\b).*(?:[:{]|; ?(?:then|do))$",
                r"(?:else|try|finally|do|begin|then|default)\s*[:{]?$",
                r"(?:end|fi|done|esac|pass|break|continue|return)\s*;?$",
                r#"return [\w"'(\[{\-!][^!?]*[^.!?:]$"#,
                r#"[A-Za-z_$][A-Za-z0-9_.$\[\]"']*(?:\s*:\s*[A-Za-z0-9_<>\[\], |]+)?\s*(?:=|:=|\+=|-=|\|=)\s*\S"#,
                r"[A-Za-z_$][\w.$:>-]*\(.*\)\s*[;{:,]?$",
                r".*[\w)\]]\(.*\)\s*;$",
                r".*\{$",
                r"</?[a-zA-Z][\w-]*(?:\s[^>]*)?/?>",
                r#"["'][\w .-]+["']\s*:\s"#,
                r"\[[a-z][\w.-]*\]$",
                // `key: value`, not "note: a whole sentence".
                r"(?:- )?[a-z_][A-Za-z0-9_.-]*:(?:\s+\S+(?:\s+\S+){0,3})?$",
                r"\$ \S|PS [A-Z]:|[A-Z]:\\\S*>",
                r"(?:SELECT|INSERT INTO|UPDATE|DELETE FROM|CREATE (?:TABLE|INDEX|VIEW)|ALTER TABLE|DROP TABLE|FROM|WHERE|(?:LEFT |INNER )?JOIN|ORDER BY|GROUP BY|VALUES|RUN|COPY|WORKDIR|CMD|ENV|EXPOSE|ENTRYPOINT)\b",
                r"[A-Z][A-Z0-9_]+=\S",
            ]
            .join("|")
        ))
        .expect("code")
    });
    /// Programs a line of a shell begins with.
    const PROGRAMS: &[&str] = &[
        "npm", "npx", "pnpm", "yarn", "bun", "bunx", "node", "deno", "pip", "pip3", "pipx", "uv", "uvx", "python", "python3", "poetry", "conda", "git", "gh", "cd", "ls", "mkdir", "rm", "cp", "mv", "curl", "wget", "sudo", "apt", "apt-get", "brew", "docker",
        "docker-compose", "kubectl", "helm", "terraform", "cargo", "rustup", "dotnet", "java", "javac", "mvn", "gradle", "cmake", "gcc", "g++", "clang", "ssh", "scp", "chmod", "chown", "winget", "choco", "scoop", "powershell", "pwsh", "bundle", "rails", "php",
        "composer", "flutter", "dart", "adb", "psql", "mysql", "sqlite3", "systemctl", "tar", "unzip", "vite", "tsc", "pytest", "ruff", "go", "echo", "export", "cat", "make", "source",
    ];
    let t = line.trim();
    static BOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*\w[^*]*\*\*").expect("bold"));
    if t.is_empty() || t.contains("](") || BOLD.is_match(t) {
        return false;
    }
    if t.chars().all(|c| "(){}[];,".contains(c)) || SHAPES.is_match(t) {
        return true;
    }
    let mut words = t.split_whitespace();
    let first = words.next().unwrap_or("");
    // "go", "make" and "cat" are words too: an option, a path or one word more.
    let next = words.next();
    let argued = next.is_none_or(|w| w.starts_with(['-', '.', '/', '$', '"', '\'']) || w.contains(['.', '/', '=', '-', '@']) || words.next().is_none());
    PROGRAMS.contains(&first) && !t.ends_with(['.', '!', '?', ':']) && !t.contains(only_vietnamese) && (argued || !matches!(first, "go" | "make" | "cat" | "echo" | "export" | "source"))
}

/// The lines of a text and where each belongs.
pub(super) fn parts(text: &str) -> Vec<(Range<usize>, Part)> {
    let mut r = Reader::default();
    let mut out: Vec<(Range<usize>, Part)> = Vec::new();
    let mut from = 0;
    for line in text.split('\n') {
        let part = r.line(line);
        if part != Part::Unsure {
            settle(&mut out, if part == Part::Code { Part::Code } else { Part::Text });
        }
        out.push((from..from + line.len(), part));
        from += line.len() + 1;
    }
    settle(&mut out, Part::Text);
    out
}

/// What the unsure lines at the end of `list` turned out to be.
fn settle(list: &mut [(Range<usize>, Part)], is: Part) {
    for (_, p) in list.iter_mut().rev().take_while(|(_, p)| *p == Part::Unsure) {
        *p = is;
    }
}

/// `text` without its code: no blocks, no code that stands without one.
pub(super) fn without_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (r, _) in parts(text).into_iter().filter(|(_, p)| !matches!(p, Part::Code | Part::Fence)) {
        out.push_str(&text[r]);
        out.push('\n');
    }
    out
}

/// `text` without its code blocks.
fn without_fences(text: &str) -> String {
    let mut r = Reader::default();
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let inside = r.in_fence();
        if r.line(line) != Part::Fence && !inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// What people read as sentences: no code blocks, no `code`, no addresses, no
/// quotations.
fn prose(text: &str) -> String {
    static OUT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"`[^`\n]*`|https?://\S+|"[^"\n]*"|“[^”\n]*”|«[^»\n]*»"#).expect("prose"));
    OUT.replace_all(&without_fences(text), " ").into_owned()
}

/// `text` without its code, in lines and in blocks.
pub(super) fn words_only(text: &str) -> String {
    let text = without_code(text);
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut at = 0;
        for r in code_spans(line) {
            out.push_str(&line[at..r.start]);
            out.push(' ');
            at = r.end;
        }
        out.push_str(&line[at..]);
        out.push('\n');
    }
    out
}

/// What of a line people read as words, for a word that programs use as well
/// ("ok" in `res.ok`): nothing of code, unless a sentence stands there, and of
/// what is in backticks only one word by itself.
pub(super) fn said(line: &str, part: Part) -> String {
    if matches!(part, Part::Code | Part::Fence) {
        return if is_sentence(line.trim()) { line.to_string() } else { String::new() };
    }
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    for r in code_spans(line) {
        out.push_str(&line[at..r.start]);
        let code = line[r.clone()].trim_matches(|c: char| c == '`' || c.is_whitespace());
        out.push_str(if code.chars().all(char::is_alphanumeric) { code } else { " " });
        at = r.end;
    }
    out.push_str(&line[at..]);
    out
}

/// ... of a whole text.
pub(super) fn all_said(text: &str) -> String {
    parts(text).into_iter().map(|(r, p)| said(&text[r], p)).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------- Markdown

/// Takes the pairs of `mark` off the words they stand around, where `fits`
/// finds nothing against it.
fn unmarked(text: &str, mark: &str, fits: impl Fn(&str) -> bool) -> String {
    let sign = mark.chars().next().unwrap_or('*');
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(at) = text[i..].find(mark).map(|k| k + i) {
        let inner = at + mark.len();
        let before = text[..at].chars().last();
        let next = text[inner..].chars().next();
        // As Markdown has it: "2 * 3", "*.md" and "a*b" open nothing.
        let starts = !before.is_some_and(|c| c.is_alphanumeric() || c == '\\' || mark.len() == 1 && c == sign) && next.is_some_and(|c| c.is_alphanumeric() || opens(c) || two_sided(c) && (mark.len() > 1 || c != sign) || c == '\u{FFFC}' || mark.len() > 1 && !c.is_whitespace());
        let close = starts.then(|| {
            text[inner..].match_indices(mark).map(|(k, _)| inner + k).find(|k| {
                let last = text[inner..*k].chars().last();
                let behind = text[k + mark.len()..].chars().next();
                last.is_some_and(|c| !c.is_whitespace()) && (mark.len() > 1 || !behind.is_some_and(|c| c.is_alphanumeric() || c == sign) && last != Some(sign))
            })
        });
        match close.flatten().filter(|k| fits(&text[inner..*k])) {
            Some(mut k) => {
                // "***x***": the inner pair is the next one's.
                while text[k + mark.len()..].starts_with(sign) && mark.len() > 1 {
                    k += sign.len_utf8();
                }
                out.push_str(&text[i..at]);
                out.push_str(&text[inner..k]);
                i = k + mark.len();
            }
            None => {
                out.push_str(&text[i..inner]);
                i = inner;
            }
        }
    }
    out.push_str(&text[i..]);
    out
}

/// The marks inside a line taken off: links, bold and italic type, backticks.
/// What stands in backticks stays as it is.
fn inline_plain(line: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!?\[([^\]]*)\]\(((?:[^()\s]|\([^()\s]*\))*)[^)]*\)").expect("link"));
    /// Stands for what was in backticks.
    const HOLE: char = '\u{FFFC}';
    let spans = if line.contains(HOLE) { Vec::new() } else { code_spans(line) };
    let mut codes = Vec::new();
    let mut l = String::with_capacity(line.len());
    let mut at = 0;
    for r in spans {
        l.push_str(&line[at..r.start]);
        l.push(HOLE);
        let code = line[r.clone()].trim_matches('`');
        // "`` `a` ``": the spaces belong to the marks.
        codes.push(code.strip_prefix(' ').and_then(|c| c.strip_suffix(' ')).filter(|c| !c.trim().is_empty()).unwrap_or(code));
        at = r.end;
    }
    l.push_str(&line[at..]);
    l = LINK
        .replace_all(&l, |c: &regex::Captures| {
            // `handlers[0](event)` is a call.
            let whole = c.get(0).expect("the match");
            if l[..whole.start()].ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | ']')) {
                return whole.as_str().to_string();
            }
            let (words, to) = (c[1].trim(), &c[2]);
            if words.is_empty() || words == to { to.to_string() } else if to.is_empty() { c[1].to_string() } else { format!("{} ({to})", &c[1]) }
        })
        .into_owned();
    // `**/test/**` is a path, `__init__` a name.
    let several = |t: &str| t.contains(char::is_whitespace) || !t.is_ascii();
    l = unmarked(&l, "**", |t| !t.starts_with(['/', '\\']) && !t.ends_with(['/', '\\']) && !t.trim_matches('*').is_empty() && !t.trim_matches('*').contains('*'));
    l = unmarked(&l, "__", |t| several(t) && !t.contains("__"));
    l = unmarked(&l, "~~", |t| !t.contains('~'));
    l = unmarked(&l, "*", |t| !t.contains('*'));
    l = unmarked(&l, "_", |t| several(t) && !t.contains('_'));
    if codes.is_empty() {
        return l;
    }
    let mut codes = codes.into_iter();
    l.chars().fold(String::with_capacity(line.len()), |mut out, c| {
        match (c == HOLE).then(|| codes.next()).flatten() {
            Some(code) => out.push_str(code),
            None => out.push(c),
        }
        out
    })
}

/// The cells of a table's row.
pub(super) fn cells(row: &str) -> Vec<&str> {
    let t = row.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').filter(|r| !r.ends_with('\\')).unwrap_or(t);
    let spans = code_spans(t);
    let mut out = Vec::new();
    let mut from = 0;
    for (i, _) in t.match_indices('|').filter(|(i, _)| !t[..*i].ends_with('\\') && !spans.iter().any(|r| r.contains(i))) {
        out.push(t[from..i].trim());
        from = i + 1;
    }
    out.push(t[from..].trim());
    out
}

/// A line of prose, a list or a table without its Markdown. `head`: the first
/// row of a table; `vi`: the answer is in Vietnamese.
fn line_without_markdown(line: &str, part: Part, head: bool, vi: bool) -> String {
    static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}#{1,6}\s+").expect("heading"));
    static BULLET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)[-*+]\s+(?:\[([ xX])\]\s+)?").expect("bullet"));
    static QUOTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s{0,3}(?:>\s?)+").expect("quote"));
    if part == Part::Row {
        let mut list: Vec<String> = cells(line).into_iter().map(|c| inline_plain(&c.replace("\\|", "|"))).collect();
        // Above the names of the rows stands nothing.
        if head && list.len() > 1 && list[0].is_empty() {
            list.remove(0);
        }
        // An empty cell says something too: that nothing is there.
        let none = if vi { "(trống)" } else { "(empty)" };
        return list.into_iter().map(|c| if c.is_empty() { none.to_string() } else { c }).collect::<Vec<_>>().join(" – ");
    }
    let mut l = line.to_string();
    // "> 18 tuổi" is no quotation.
    if let Some(m) = QUOTE.find(&l).filter(|m| !l[m.end()..].starts_with(|c: char| c.is_ascii_digit())) {
        l = l[m.end()..].to_string();
    }
    l = HEAD.replace(&l, "").into_owned();
    // A task that is done keeps its mark.
    l = BULLET.replace(&l, |c: &regex::Captures| format!("{}{} ", &c[1], if c.get(2).is_some_and(|m| m.as_str() != " ") { '✓' } else { '•' })).into_owned();
    inline_plain(&l)
}

/// `line` with `f` done to what stands outside quotation marks; the blanks
/// around each part stay.
fn outside_quotes(line: &str, f: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = line;
    while !rest.is_empty() {
        let open = rest.find(['"', '`']);
        let part = &rest[..open.unwrap_or(rest.len())];
        let inner = part.trim();
        let from = part.len() - part.trim_start().len();
        if inner.is_empty() {
            out.push_str(part);
        } else {
            out.push_str(&part[..from]);
            out.push_str(f(inner).trim());
            out.push_str(&part[from + inner.len()..]);
        }
        let Some(open) = open else { break };
        let mark = rest[open..].chars().next().unwrap_or('"');
        let end = rest[open + 1..].find(mark).map_or(rest.len(), |e| open + e + 2);
        out.push_str(&rest[open..end]);
        rest = &rest[end..];
    }
    out.trim_end().to_string()
}

/// What [`Tidy`] puts right.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Wanted {
    pub no_emoji: bool,
    pub no_dash: bool,
    pub plain: bool,
    /// Code may stand there without a fence: a rule wants no Markdown.
    pub bare_code: bool,
}

impl Wanted {
    pub fn nothing(&self) -> bool {
        !(self.no_emoji || self.no_dash || self.plain)
    }
}

/// Puts an answer right line by line, as a whole or while it comes: emoji and
/// long dashes go, Markdown becomes plain text. Code stays as it is; of a code
/// block under "no Markdown" only the marks around it go.
#[derive(Debug, Default, Clone)]
pub(super) struct Tidy {
    want: Wanted,
    reader: Reader,
    /// Lines that wait for the next one ([`Part::Unsure`]).
    held: Vec<String>,
    vi: bool,
    /// Something was handed out that is no empty line.
    began: bool,
}

impl Tidy {
    pub fn new(want: Wanted) -> Self {
        Self { want, ..Default::default() }
    }

    /// Takes a whole line; `out` gets what it becomes: nothing when it goes or
    /// has to wait, more lines when some have waited for it.
    pub fn line(&mut self, line: &str, out: &mut Vec<String>) {
        let in_fence = self.reader.in_fence();
        // Without its fence code is known by its looks, if there is more of it
        // than two words with a colon.
        let bare = (self.want.plain || self.want.bare_code) && !in_fence && self.reader.clone().line(line) == Part::Code && (self.reader.code || line.contains(['(', '[', '{', '=', ';', '"', '\'', '<']));
        let mut l = line.to_string();
        // (A block whose fence goes is read as text, too.)
        let unfenced = in_fence && (self.want.plain || self.want.bare_code) && !is_fence(line);
        if (bare || unfenced) && (self.want.no_emoji || self.want.no_dash) {
            // "S = 40-48 kg 😊" is no code; and where it is, a program holds
            // pictures only in its texts.
            l = outside_quotes(&l, |t| {
                let t = if self.want.no_emoji { line_without_emoji(t) } else { t.to_string() };
                if self.want.no_dash { line_without_dash(&t) } else { t }
            });
        }
        if !in_fence && !bare {
            if self.want.no_emoji {
                l = line_without_emoji(&l);
                if l.trim().is_empty() && !line.trim().is_empty() {
                    return;
                }
            }
            if self.want.no_dash {
                l = line_without_dash(&l);
            }
        }
        if !self.want.plain {
            // Only code blocks matter here.
            self.reader.line(line);
            return self.give(l, out);
        }
        let rows = self.reader.rows;
        let part = self.reader.line(&l);
        self.vi |= !in_fence && l.contains(only_vietnamese);
        if part == Part::Unsure {
            return self.held.push(l);
        }
        self.release(part == Part::Code && !in_fence, out);
        match part {
            Part::Fence | Part::Ruler => {}
            Part::Code | Part::Blank => self.give(l, out),
            p => self.give(line_without_markdown(&l, p, rows == 0, self.vi), out),
        }
    }

    /// The end of the answer.
    pub fn finish(&mut self, out: &mut Vec<String>) {
        self.release(false, out);
    }

    /// What of a line that is still being written will stay as it is.
    pub fn begun(&self, line: &str) -> String {
        if self.want.plain {
            return String::new();
        }
        if self.reader.in_fence() || self.want.nothing() {
            return line.to_string();
        }
        let mut l = line[..settled(line)].to_string();
        if self.want.no_emoji {
            l = line_without_emoji(&l);
        }
        if self.want.no_dash {
            l = line_without_dash(&l);
        }
        l
    }

    fn release(&mut self, code: bool, out: &mut Vec<String>) {
        for l in std::mem::take(&mut self.held) {
            if code {
                self.give(l, out);
            } else if !l.trim().chars().all(|c| c == '-') {
                let plain = line_without_markdown(&l, Part::Text, false, self.vi);
                self.give(plain, out);
            }
        }
    }

    fn give(&mut self, line: String, out: &mut Vec<String>) {
        // What stood above the first words is gone.
        if !self.began && line.trim().is_empty() {
            return;
        }
        let first = !std::mem::replace(&mut self.began, true);
        out.push(if first && self.want.plain { line.trim_start().to_string() } else { line });
    }
}

/// `text` with everything put right that `want` names.
pub(super) fn tidied(text: &str, want: Wanted) -> String {
    let touched = want.plain || want.no_emoji && text.contains(|c| is_emoji(c) || c == '\u{FE0F}') || want.no_dash && text.contains('—');
    if !touched {
        return text.to_string();
    }
    let mut t = Tidy::new(want);
    let mut out = Vec::new();
    for l in text.split('\n') {
        t.line(l, &mut out);
    }
    t.finish(&mut out);
    let all = out.join("\n");
    if want.plain { all.trim().to_string() } else { all }
}

/// The first line of `text` that is written in Markdown.
pub(super) fn first_markdown(text: &str) -> Option<String> {
    let mut rows = 0;
    parts(text).into_iter().find_map(|(r, p)| {
        let line = &text[r];
        rows = if p == Part::Row { rows + 1 } else { 0 };
        let marked = match p {
            Part::Fence | Part::Ruler => true,
            Part::Blank | Part::Code => false,
            p => line_without_markdown(line, p, rows == 1, false).trim_end() != line.trim_end(),
        };
        marked.then(|| line.trim().to_string())
    })
}

// --------------------------------------------------------------- sentences

/// Whether the dot behind `word` only shortens it. `before`: the sentence up
/// to it; `after`: what follows the dot.
fn shortened(word: &str, before: &str, after: &str) -> bool {
    /// Titles and the like; the short ones only with a capital, for "ls" is a
    /// command and "ts" ends file names.
    const TITLES: &[&str] = &["tp", "mr", "mrs", "ms", "dr", "prof", "ths", "pgs", "vs", "jr", "sr", "ltd", "inc", "sđt", "tel"];
    const WITH_CAPITAL: &[&str] = &["st", "ts", "gs", "bs", "ks", "ls", "sg", "co", "tt", "đc", "đt"];
    /// What stands in front of a letter that names a thing, not a person.
    const LABELS: &[&str] = &[
        "gói", "nhóm", "loại", "size", "phòng", "câu", "phần", "mục", "hạng", "lớp", "khu", "toà", "tòa", "lô", "tầng", "bản", "ý", "điểm", "cỡ", "mẫu", "option", "plan", "part", "section", "vitamin", "type", "grade", "team", "group", "answer", "point",
    ];
    let low = word.to_lowercase();
    let first = word.chars().next().is_some_and(char::is_uppercase);
    let after = after.trim_start();
    let next = after.chars().next();
    let capital = next.is_some_and(char::is_uppercase);
    // "e.g. this", "U.S. Army"; "phở, v.v. Anh thích gì?" and "3 p.m. Nhớ
    // nhé." are ends. "a.rs" is a file.
    if word.contains('.') {
        let letters = low == "ph.d" || !word.starts_with('.') && word.split('.').all(|p| p.chars().count() == 1 && p.chars().all(char::is_alphabetic));
        return letters && !(capital && matches!(low.as_str(), "v.v" | "a.m" | "p.m"));
    }
    match low.as_str() {
        "etc" | "vv" => !capital,
        "no" => next.is_some_and(|c| c.is_ascii_digit()),
        w if TITLES.contains(&w) || first && WITH_CAPITAL.contains(&w) => true,
        // "J. Smith", "Nguyễn Văn A. đã gọi"; "Lấy gói A. Gói này rẻ." and
        // "Chọn A. Nếu không …" are ends.
        w if first && w.len() == 1 => {
            let mut list = before.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
            let label = list.next_back();
            let opens = list.next_back().is_none();
            // "J. K. Rowling": another initial follows.
            !capital || after.chars().nth(1) == Some('.') || label.is_none_or(|l| l.starts_with(char::is_uppercase) && !(opens && l.contains(only_vietnamese)) && !LABELS.contains(&l.to_lowercase().as_str()))
        }
        _ => false,
    }
}

/// The sentences of a text, as byte ranges: up to `.`, `!`, `?`, `…` before a
/// space, or a line's end. A dot in a number, an address, an abbreviation or
/// behind an initial ends none.
pub(super) fn sentences(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    let mut end = |from: &mut usize, to: usize| {
        let s = &text[*from..to];
        let lead = s.len() - s.trim_start().len();
        if s.chars().any(char::is_alphanumeric) {
            out.push(*from + lead..*from + s.trim_end().len());
            *from = to;
        }
    };
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let (at, c) = chars[i];
        if c == '\n' {
            end(&mut from, at);
            from = from.max(at + 1).min(text.len());
            i += 1;
            continue;
        }
        if matches!(c, '.' | '!' | '?' | '…' | '。' | '！' | '？') {
            let mut j = i;
            while j + 1 < chars.len() && matches!(chars[j + 1].1, '.' | '!' | '?' | '…' | '。' | '！' | '？' | '"' | '”' | '’' | '\'' | ')' | ']' | '*' | '_' | '`' | '»') {
                j += 1;
            }
            let next = chars.get(j + 1).map(|(_, c)| *c);
            let word_at = text[from..at].char_indices().rev().take_while(|(_, c)| c.is_alphanumeric() || *c == '.').last().map_or(at, |(k, _)| from + k);
            let word = &text[word_at..at];
            let number = !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) && text[from..word_at].trim().is_empty();
            // "TP. HCM", "v.v. và", "1. Mở tệp" go on; "ạ.", "5%." and "(ba)." are ends.
            let goes_on = c == '.' && i == j && (number || shortened(word, &text[from..word_at], &text[at + 1..]));
            // A full stop of Chinese or Japanese has no space behind it.
            let wide = matches!(c, '。' | '！' | '？');
            if (wide || next.is_none_or(char::is_whitespace)) && !goes_on {
                let to = chars.get(j + 1).map_or(text.len(), |(k, _)| *k);
                end(&mut from, to);
            }
            i = j + 1;
            continue;
        }
        i += 1;
    }
    end(&mut from, text.len());
    out
}

/// How many words `text` has.
pub(super) fn words(text: &str) -> usize {
    text.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

// ---------------------------------------------------------------- language

/// Letters only Vietnamese has.
pub(super) fn only_vietnamese(c: char) -> bool {
    matches!(
        c.to_lowercase().next().unwrap_or(c),
        'ă' | 'đ' | 'ơ' | 'ư'
            | 'ả' | 'ạ'
            | 'ằ' | 'ắ' | 'ẳ' | 'ẵ' | 'ặ'
            | 'ầ' | 'ấ' | 'ẩ' | 'ẫ' | 'ậ'
            | 'ẻ' | 'ẽ' | 'ẹ'
            | 'ề' | 'ế' | 'ể' | 'ễ' | 'ệ'
            | 'ỉ' | 'ĩ' | 'ị'
            | 'ỏ' | 'ọ'
            | 'ồ' | 'ố' | 'ổ' | 'ỗ' | 'ộ'
            | 'ờ' | 'ớ' | 'ở' | 'ỡ' | 'ợ'
            | 'ủ' | 'ũ' | 'ụ'
            | 'ừ' | 'ứ' | 'ử' | 'ữ' | 'ự'
            | 'ỳ' | 'ỷ' | 'ỹ' | 'ỵ'
    )
}

fn marked(c: char) -> bool {
    only_vietnamese(c) || matches!(c.to_lowercase().next().unwrap_or(c), 'à' | 'á' | 'â' | 'ã' | 'è' | 'é' | 'ê' | 'ì' | 'í' | 'ò' | 'ó' | 'ô' | 'õ' | 'ù' | 'ú' | 'ý')
}

/// Letters of a script neither Vietnamese nor English is written in.
pub(super) fn other_script(c: char) -> bool {
    matches!(c as u32, 0x0400..=0x052F | 0x0590..=0x08FF | 0x0900..=0x0E7F | 0x1100..=0x11FF | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0x20000..=0x2FFFF)
}

/// Words that tell the two languages apart where accents do not.
fn english_word(w: &str) -> bool {
    const W: &[&str] = &[
        "the", "is", "are", "was", "were", "and", "of", "for", "with", "this", "that", "these", "those", "it", "its", "you", "your", "have", "has", "had", "not", "all", "now", "done", "here", "there", "from", "will", "would", "can", "could", "should",
        "which", "what", "when", "where", "then", "than", "but", "if", "or", "as", "at", "by", "be", "been", "we", "they", "he", "she", "his", "her", "them", "their", "our", "just", "also", "need", "needs", "let", "me", "know", "sure", "yes", "please",
        "created", "updated", "added", "fixed", "changed", "removed", "passed", "works", "into", "out", "up", "so", "some", "any", "more", "one", "two", "after", "before", "because", "about", "does", "did", "do", "i", "i'm", "i've", "it's", "that's", "you're", "don't", "can't",
        "how", "why", "who", "only", "other", "very", "being", "while", "must", "might", "thanks", "thank", "hello", "successfully", "completed", "i'll", "i'd", "we're", "we've", "we'll", "they're", "there's", "isn't", "aren't", "wasn't", "doesn't", "didn't", "won't", "couldn't", "shouldn't",
    ];
    W.contains(&w)
}

/// Common Vietnamese words typed without accents.
fn bare_vietnamese_word(w: &str) -> bool {
    const W: &[&str] = &[
        "khong", "duoc", "nhung", "nguoi", "cua", "trong", "voi", "minh", "toi", "nay", "viec", "gui", "tien", "thue", "cac", "cho", "roi", "xong", "tep", "chay", "sua", "ban", "va", "hoac", "neu", "khi", "thi", "dang", "da", "se", "can", "phai", "lam", "biet", "nhe",
    ];
    W.contains(&w)
}

/// Words that make a sentence of Vietnamese ones: without any of them a few
/// are only what something is called ("Áo thun: 180,000 VND", "bún chả").
fn vietnamese_grammar(w: &str) -> bool {
    const W: &[&str] = &[
        "là", "và", "của", "có", "không", "được", "này", "cho", "với", "một", "các", "những", "đã", "đang", "sẽ", "ở", "thì", "mà", "nhưng", "khi", "nếu", "để", "rồi", "nhé", "nha", "ạ", "dạ", "vâng", "bạn", "mình", "tôi", "em", "anh", "chị", "xin", "chào", "ơn", "đúng", "xong", "còn", "hết",
        "chưa", "phải", "cũng", "rất", "như", "từ", "đến", "vì", "nên", "hay", "hoặc", "gì", "nào", "đây", "đó", "thôi", "lại", "vào", "lên", "xuống", "bị", "bởi", "theo", "sau", "trước", "trên", "dưới", "giúp", "hãy", "cần", "muốn", "biết", "thấy", "làm", "đi", "nữa",
    ];
    W.contains(&w)
}

/// Whether `ws` hold words that one other language in Latin letters is known
/// by. Not "la", "em", "do" and "con": those are Vietnamese as well.
fn foreign(ws: &[&str]) -> bool {
    const W: &[&[&str]] = &[
        &["le", "les", "des", "une", "est", "vous", "nous", "pour", "avec", "dans", "que", "qui", "sur", "pas", "votre", "notre", "sont", "du", "et", "aux", "cette", "je"],
        &["el", "los", "las", "una", "es", "para", "por", "que", "está", "usted", "sus", "muy", "del", "pero", "nuestro", "puede", "puedo", "tenemos", "más", "eso", "esta", "este", "hola", "gracias", "qué", "cómo", "necesitas"],
        &["der", "das", "und", "ist", "nicht", "ein", "eine", "mit", "für", "sie", "wir", "ich", "auf", "von", "zu", "auch", "sind", "haben", "können"],
        &["yang", "untuk", "dengan", "kami", "anda", "ini", "itu", "tidak", "ada", "dari", "bisa", "akan", "silakan", "kapan", "saja", "layanan"],
        &["os", "uma", "com", "você", "não", "para", "são", "mais", "seu", "nós", "temos", "pode"],
        &["il", "gli", "una", "che", "non", "sono", "abbiamo", "può", "della", "è", "puoi"],
    ];
    W.iter().map(|l| ws.iter().filter(|w| l.contains(w)).count()).max().is_some_and(|n| n >= 2 && n * 5 >= ws.len())
}

/// A sentence that is only names: "The Godfather, Forrest Gump", "Trần Hưng
/// Đạo". It is in no language.
fn only_names(ws: &[&str]) -> bool {
    const SMALL: &[&str] = &["of", "the", "and", "to", "in", "on", "a", "an", "at", "for", "with", "by", "from", "or", "de", "la", "và", "của", "ở"];
    let named = |w: &str| w.chars().find(|c| c.is_alphabetic()).is_some_and(char::is_uppercase);
    ws.len() >= 2 && ws.iter().all(|w| named(w) || SMALL.contains(w)) && ws.iter().filter(|w| named(w)).count() * 2 >= ws.len() && ws.iter().any(|w| w.contains(char::is_lowercase))
}

/// What a text is written in, by its sentences.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Tongue {
    /// Letters in sentences of each language.
    pub vietnamese: usize,
    pub english: usize,
    /// ... and in another language in Latin letters.
    pub foreign: usize,
    /// Letters of a few Vietnamese words by themselves: what goods are called.
    pub labels: usize,
    /// Letters of other scripts.
    pub other: usize,
    /// The first words in another script.
    pub sample: String,
    /// The first sentence in each language.
    pub first_vietnamese: String,
    pub first_english: String,
    pub first_foreign: String,
}

pub(super) fn tongue(text: &str) -> Tongue {
    tongue_of(&prose(text))
}

/// [`tongue`] of a text that holds nothing but what is spoken.
pub(super) fn tongue_of(text: &str) -> Tongue {
    let mut out = Tongue::default();
    let list = sentences(text);
    for r in &list {
        let s = &text[r.clone()];
        let other = s.chars().filter(|c| other_script(*c)).count();
        if other > 0 {
            if out.other == 0 {
                out.sample = s.split(|c| !other_script(c)).find(|w| !w.is_empty()).unwrap_or("").chars().take(20).collect();
            }
            out.other += other;
        }
        let letters = s.chars().filter(|c| c.is_alphabetic() && !other_script(*c)).count();
        let spelled = s.replace('’', "'");
        let raw: Vec<&str> = spelled.split(|c: char| !(c.is_alphanumeric() || c == '\'')).filter(|w| w.chars().any(|c| c.is_alphabetic() && !other_script(c))).collect();
        if raw.is_empty() || only_names(&raw) {
            continue;
        }
        let low: Vec<String> = raw.iter().map(|w| w.to_lowercase()).collect();
        let ws: Vec<&str> = low.iter().map(String::as_str).collect();
        let en = ws.iter().filter(|w| english_word(w)).count();
        let bare_vi = ws.iter().filter(|w| bare_vietnamese_word(w)).count();
        // A word with a capital is a name ("Nguyễn Văn An", "Phở Bò"), but not
        // at the beginning of a sentence that has nothing English in it.
        let name = |w: &str, i: usize| {
            let capital = |w: &str| w.chars().next().is_some_and(char::is_uppercase) && w.chars().skip(1).any(char::is_lowercase);
            capital(w) && (i > 0 || en > 0 || raw.get(1).is_some_and(|n| capital(n)))
        };
        let vi: Vec<&str> = raw.iter().enumerate().filter(|(i, w)| w.chars().any(marked) && !name(w, *i)).map(|(_, w)| *w).collect();
        // Letters neither language has: ç, ñ, ü.
        let alien = foreign(&ws) || s.chars().any(|c| c.is_alphabetic() && !c.is_ascii() && !marked(c) && !other_script(c));
        // One accented word may be a café.
        let strong = vi.iter().any(|w| w.contains(only_vietnamese)) || vi.len() >= 2 && !alien;
        let n = ws.len();
        let vi = vi.len();
        let grammar = ws.iter().any(|w| vietnamese_grammar(w));
        // "Your bánh mì order is ready.", "Bún chả, phở and bánh mì are …".
        let strong = strong && !(en >= 2 && (en >= vi || !grammar) && vi * 2 < n);
        let first = |slot: &mut String| {
            if slot.is_empty() {
                *slot = s.chars().take(60).collect();
            }
        };
        if vi > 0 && strong && n <= 4 && !grammar {
            out.labels += letters;
        } else if vi * 5 >= n && vi > 0 && strong || vi == 0 && bare_vi >= 2 && bare_vi > en {
            first(&mut out.first_vietnamese);
            out.vietnamese += letters;
        } else if en >= 2 && en * 5 >= n && (vi * 5 < n || !strong) || n <= 6 && en >= 1 && vi == 0 && bare_vi == 0 && (n >= 2 || list.len() == 1 && letters > 3) {
            first(&mut out.first_english);
            out.english += letters;
        } else if alien && !strong && bare_vi == 0 && n >= 3 {
            first(&mut out.first_foreign);
            out.foreign += letters;
        }
    }
    out
}

/// Whether some sentence of `text` is Vietnamese.
pub(super) fn in_vietnamese(text: &str) -> bool {
    let t = tongue(text);
    t.vietnamese + t.labels > 0
}

/// Truncate `text` to at most `max_chars` Unicode scalar values.
pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return text.chars().take(max_chars).collect();
    }
    let mut s: String = text.chars().take(max_chars - 1).collect();
    s.push('…');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_spelling_joins_what_reads_the_same() {
        for (a, b) in [("Hoá đơn", "hóa đơn"), ("THUỶ", "thủy"), ("Ｃａｍ kết", "cam kết"), ("с\u{200b}am", "cam"), ("khoẻ", "khỏe")] {
            assert_eq!(one_spelling(a), one_spelling(b), "{a}");
        }
        assert_ne!(one_spelling("dùng"), one_spelling("đừng"));
        for w in ["toán", "loại", "đoạn", "quý", "quỹ", "huỳnh", "hoãn", "hóa", "hủy", "khỏe", "giá"] {
            assert_eq!(listed(&w.to_uppercase()), w);
        }
    }

    #[test]
    fn code_is_read_as_code() {
        let code = "const x: Array<any> = [];\nfor (let i=0;i<n;i++){ console.log(i) }\nxs.map(x=>x)";
        assert_eq!(occurrences(&comparable_code(code), &comparable_code("any"), Edges::Names), 1);
        assert_eq!(occurrences(&comparable_code(code), &comparable_code("console.log"), Edges::Names), 1);
        assert_eq!(occurrences(&comparable_code("const company = any_value;"), &comparable_code("any"), Edges::Names), 0);
        assert_eq!(occurrences(&comparable("cam **kết** lãi và cam ket lai"), &comparable("cam kết lãi"), Edges::Words), 2);
        assert_eq!(occurrences(&comparable("quả cam"), &comparable("cấm"), Edges::Words), 0);
        for t in ["cam kết<br>lãi", "cam kết **\"lãi\"** 5%", "<p>cam kết</p><p>lãi</p>", "cam <b>kế</b>t “lãi”", "> cam kết\n> lãi 5%", "#cam_kết_lãi_suất", "Cam-kết-lãi nhé", "**cam**_kết_ lãi", "c&#97;m kết l&atilde;i"] {
            assert_eq!(occurrences(&comparable(t), &comparable("cam kết lãi"), Edges::Words), 1, "{t}");
        }
    }

    #[test]
    fn joined_words_are_words() {
        let count = |t: &str, w: &str| occurrences(&comparable(t), &comparable(w), Edges::Words);
        // A name of a program is one word, and a mark is none.
        assert_eq!((count("biến any_value và is_ok", "any"), count("biến any_value và is_ok", "ok"), count("_ok_ nhé", "ok")), (0, 0, 1));
        assert_eq!((count("Giảm 5️⃣0️⃣% hôm nay", "50%"), count("Giảm 30&#37; và 5&percnt;", "30% và 5%")), (1, 1));
        assert_eq!(count("cam kết - lãi", "cam kết lãi"), 0);
    }

    fn without_emoji(text: &str) -> String {
        tidied(text, Wanted { no_emoji: true, ..Default::default() })
    }

    fn without_dash(text: &str) -> String {
        tidied(text, Wanted { no_dash: true, ..Default::default() })
    }

    fn without_markdown(text: &str) -> String {
        tidied(text, Wanted { plain: true, ..Default::default() })
    }

    #[test]
    fn emoji_go_and_leave_no_holes() {
        for (with, without) in [
            ("🎉 Xong rồi! 🚀", "Xong rồi!"),
            ("- ✅ Sửa tệp\n- ❌ Lỗi", "- Sửa tệp\n- Lỗi"),
            ("Gia đình 👨‍👩‍👧 vui", "Gia đình vui"),
            ("1️⃣ Bước một", "1 Bước một"),
            ("🇻🇳 Việt Nam ❤️", "Việt Nam"),
            ("Giá → 5 ✓ ★ © 2026", "Giá → 5 ✓ ★ © 2026"),
            ("Xin chào 👋🏽 bạn 👨‍👩‍👧 nhé", "Xin chào bạn nhé"),
            // Line breaks of Markdown (two spaces) and code keep their spaces.
            ("Em giảm nhé 🎉. Được 👍!  \n    x = 1  \n🚀 Xong 🎉", "Em giảm nhé. Được!  \n    x = 1  \nXong"),
            // Marks and brackets stay beside their words.
            ("**✅ Hoàn thành**", "**Hoàn thành**"),
            ("**Xong** 🎉 rồi", "**Xong** rồi"),
            ("## 🚀 Cài đặt\n> 💡 *🔥 Mẹo:* xem (🎁 quà) nhé", "## Cài đặt\n> *Mẹo:* xem (quà) nhé"),
            ("Dạ 😊, còn hàng ạ 🥰.", "Dạ, còn hàng ạ."),
            ("Dòng một\n🎉🎉\nDòng hai", "Dòng một\nDòng hai"),
            // A sign that is the answer stays as a sign.
            ("| Xuất PDF | ❌ | ✅ |", "| Xuất PDF | ✗ | ✓ |"),
            ("| Sao | ⭐⭐⭐ |\n|---|---|\n| 🔥 Nóng | có |", "| Sao | ★★★ |\n|---|---|\n| Nóng | có |"),
            ("Chrome ✅, Safari ❌", "Chrome ✓, Safari ✗"),
            ("✅ Chrome, ❌ Safari", "✓ Chrome, ✗ Safari"),
            ("Bước 1 ➡️ Bước 2", "Bước 1 → Bước 2"),
            ("Lưu tệp: ✔️", "Lưu tệp: ✓"),
        ] {
            assert_eq!(without_emoji(with), without);
            assert_eq!(without_emoji(without), without, "once is enough");
        }
        // Code is what it is.
        for code in ["```python\nICON = {\"nắng\": \"☀️\", \"mưa\": \"🌧️\"}\n```", "Gõ `print(\"🎉\")` để thử.", "~~~\n✅ ok\n~~~"] {
            assert_eq!(without_emoji(code), code);
        }
        assert_eq!(without_emoji("```\n🎉\n```\n🎉 Hết"), "```\n🎉\n```\nHết");
    }

    #[test]
    fn only_the_long_dash_goes() {
        for (with, without) in [
            ("Done — all tests pass — nothing left.", "Done - all tests pass - nothing left."),
            ("Xong—nhé, từ 10—20 tệp.", "Xong - nhé, từ 10-20 tệp."),
            ("— Một\n  — Hai", "- Một\n  - Hai"),
            ("**Chú ý** — đọc \"kỹ\" — nhé", "**Chú ý** - đọc \"kỹ\" - nhé"),
        ] {
            assert_eq!(without_dash(with), without);
        }
        // Lists in lists and YAML keep their columns, with a dash elsewhere too.
        let nested = "- Cài đặt\n  - Tải Node.js\n    - Bản 20  - LTS";
        let yaml = "```yaml\njobs:\n  build:\n    steps:\n      - name: Checkout — main\n        uses: actions/checkout@v4\n```";
        for t in [nested, yaml, "Chạy `git log --format=\"%h — %s\"` nhé."] {
            assert_eq!(without_dash(t), t);
        }
        assert_eq!(without_dash(&format!("A — B\n{nested}\n{yaml}")), format!("A - B\n{nested}\n{yaml}"));
    }

    #[test]
    fn markdown_becomes_plain_text() {
        let md = "## Kết quả\n\n**Xong** rồi, xem [tệp](a.rs) và `x_y`.\n\n- một\n- [ ] hai\n1. ba\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n```rust\nlet a = b * c;\n```";
        assert_eq!(without_markdown(md), "Kết quả\n\nXong rồi, xem tệp (a.rs) và x_y.\n\n• một\n• hai\n1. ba\n\nA – B\n1 – 2\n\nlet a = b * c;");
        assert_eq!(first_markdown(&without_markdown(md)), None);
        assert_eq!(first_markdown("Giá 5 * 3 = 15, tệp a_b_c.").as_deref(), None);
        assert_eq!(first_markdown("Xong.\n\n# Tiêu đề").as_deref(), Some("# Tiêu đề"));
        for (with, without) in [
            // Names, paths and sums are no marks.
            ("Hàm __init__ chạy trước", "Hàm __init__ chạy trước"),
            ("Bỏ qua `**/test/**` và **/dist/**", "Bỏ qua **/test/** và **/dist/**"),
            ("2 ** 3 ** 2 là 512, 2 * 3 * 4 là 24", "2 ** 3 ** 2 là 512, 2 * 3 * 4 là 24"),
            ("Dùng `**kwargs` và `_id`, *không phải* __cả hai cái__", "Dùng **kwargs và _id, không phải cả hai cái"),
            ("***Rất*** ~~cũ~~ _nghiêng nhẹ_", "Rất cũ nghiêng nhẹ"),
            ("> 18 tuổi mới được vào\n> Trích lời ai đó", "> 18 tuổi mới được vào\nTrích lời ai đó"),
            ("- [x] Đã làm\n- [ ] Chưa làm", "✓ Đã làm\n• Chưa làm"),
            ("[https://a.vn](https://a.vn) và ![ảnh](b.png)", "https://a.vn và ảnh (b.png)"),
            // An empty cell says that nothing is there.
            ("| Size | Còn hàng | Hết hàng |\n|---|:-:|---|\n| S | x |  |\n| M |  | **x** |", "Size – Còn hàng – Hết hàng\nS – x – (trống)\nM – (trống) – x"),
            ("|  | Free | Pro |\n|---|---|---|\n| PDF export |  | yes |", "Free – Pro\nPDF export – (empty) – yes"),
        ] {
            assert_eq!(without_markdown(with), without);
        }
    }

    #[test]
    fn code_stays_as_it_is() {
        let blocks = [
            "class Xe:\n    def __init__(self, ten):\n        # tên xe\n        self.ten = ten\n\n    def chay(self, **kwargs):\n        return f\"{self.ten} chạy\"\n\nif __name__ == '__main__':\n    Xe('A').chay()",
            "# cài gói\nnpm install express\n\n# chạy thử\nnode app.js --port 3000",
            "services:\n  web:\n    image: nginx\n    ports:\n      - \"80:80\"\n      - \"443:443\"",
            "- name: Checkout\n  uses: actions/checkout@v4\n- name: Build\n  run: npm ci",
            "function tong(a, b) {\n  // cộng hai số\n  return a * b * 2;\n}",
            "SELECT *\nFROM don_hang\nWHERE ngay > '2026-01-01'",
        ];
        for code in blocks {
            // Only the fence around it goes, and it is known for code without one.
            let once = without_markdown(&format!("Đây là mã bạn cần:\n\n```py\n{code}\n```\n\nBạn chạy thử nhé."));
            assert_eq!(once, format!("Đây là mã bạn cần:\n\n{code}\n\nBạn chạy thử nhé."));
            assert_eq!(without_markdown(&once), once);
            assert_eq!(first_markdown(&once), None);
            assert_eq!(without_markdown(code), code, "sent without a fence");
        }
        // Words are none, whatever they look like.
        for (with, without) in [("# Cài đặt\nBạn cần Node.js bản 20.", "Cài đặt\nBạn cần Node.js bản 20."), ("# Import\n- **Bước 1**: mở tệp", "Import\n• Bước 1: mở tệp"), ("**Lưu ý:** xem kỹ", "Lưu ý: xem kỹ"), ("Tổng: 5\n- Áo: **3**", "Tổng: 5\n• Áo: 3")] {
            assert_eq!(without_markdown(with), without);
        }
    }

    #[test]
    fn a_block_that_is_never_closed_takes_nothing_with_it() {
        let lie = |text: &str| {
            let sign = |b: &Block| match b {
                Block::Out => '.',
                Block::Edge => '#',
                Block::In => 'x',
                Block::Open => '?',
            };
            blocks(&text.lines().collect::<Vec<_>>()).iter().map(sign).collect::<String>()
        };
        for (text, want) in [
            ("a\n```bash\nx\n```\nb", ".#x#."),
            ("~~~\n```\n~~~\nb", "#x#."),
            ("````md\n```js\nx\n```\n````\nb", "#xxx#."),
            // Opened and closed on one line.
            ("```npm run build```\na", ".."),
            ("```bash\nx\n\na", "?..."),
            // Another one begins before it is closed.
            ("```bash\nx\na\n```js\ny\n```\nb", "?..#x#."),
            // As the first line of a list item.
            ("- ```bash\n  x\n  ```\n- a\n- ```\n  y\n  ```", "#x#.#x#"),
            ("10. ```bash\n    x\n    ```\n11. a", "#x#."),
            ("- ```bash\n  x\n- a\n- ```js\n  y\n  ```", "?..#x#"),
            // All marks look the same: which of them was left open?
            ("```\nx\n\n## B\n- a\n```\ny\n```", "?....#x#"),
            ("```\n- x\n```\n## B\n- a\n```\ny", "#x#..?."),
            ("```\n## x\n- y\n```\na", "#xx#."),
        ] {
            assert_eq!(lie(text), want, "{text}");
        }
    }

    #[test]
    fn a_topic_is_more_than_a_syllable() {
        let about = |t: &str, w: &str| speaks_of(&comparable(t), &comparable(w));
        for t in ["Áo này giá 200.000đ ạ.", "Bảng giá mới nhất", "Giá trị đơn hàng và giá bán"] {
            assert!(about(t, "giá"), "{t}");
        }
        for t in ["Mình đánh giá cao ý tưởng này.", "Biến x có giá trị bằng 5.", "Cái giá đỡ điện thoại", "Giá như trời đẹp"] {
            assert!(!about(t, "giá"), "{t}");
        }
        assert!(about("Phí giao hàng là 20k", "giao hàng") && about("thuế GTGT", "thuế") && about("VAT 8%", "vat"));
        assert!(!about("Nhà hàng mở cửa hàng ngày", "hàng") && about("Hàng còn nhiều", "hàng"));
        // Typed without accents: a ban goes by that, too, an answer does not.
        let may = |t: &str, w: &str, plainly: bool| may_speak_of(&comparable(t), &comparable(w), plainly);
        assert!(!about("gia ao thun bao nhieu", "giá") && may("gia ao thun bao nhieu", "giá", false) && may("Giá áo thun?", "gia", true) && may("phi giao hang bao nhieu", "giao", false));
        for t in ["danh gia giup minh bai nay", "Áo của gia đình em", "sua giao dien giup minh"] {
            assert!(!may(t, "giá", false) && !may(t, "giao", false), "{t}");
        }
        assert!(!may("Đánh giá giúp mình", "gia", true) && !may("Vật liệu gì vậy?", "VAT", false));
    }

    #[test]
    fn a_word_of_a_program_is_not_said() {
        let said = |t: &str| all_said(t).to_lowercase().contains("ok");
        assert!(!said("Mình sửa như sau:\n```js\nif (!res.ok) throw new Error('x');\n```\nKiểm tra `res.ok` trước."));
        assert!(said("Ok bạn") && said("Trả về `ok` nhé") && said("```\nVâng ok bạn nhé\n```"));
    }

    #[test]
    fn sentences_end_where_people_end_them() {
        let count = |t: &str| sentences(t).len();
        assert_eq!(count("Chào bạn! Giá là 1.500.000đ. Bạn cần gì nữa không?"), 3);
        assert_eq!(count("Ở TP. HCM có bánh mì, phở, v.v. và nhiều món khác."), 1);
        assert_eq!(count("Các bước:\n1. Mở tệp\n2. Sửa dòng 3.\n3. Lưu"), 4);
        assert_eq!(count("Xem https://a.vn/x.y?z=1 nhé…"), 1);
        assert_eq!(count("Được rồi… để mình xem. "), 2);
        let t = "Một. Hai ba! Bốn";
        assert_eq!(sentences(t).into_iter().map(|r| &t[r]).collect::<Vec<_>>(), ["Một.", "Hai ba!", "Bốn"]);
        for (n, t) in [
            // What ends a polite sentence is a word like any other.
            (7, "Dạ vâng ạ. Bên em có ba gói ạ. Gói một là 5 triệu ạ. Gói hai là 6 triệu ạ. Gói ba là 7 triệu ạ. Anh chị chọn gói nào ạ. Em gửi báo giá ngay ạ."),
            (5, "Thuế là 8%. Phí là 2%. Lãi là 3%. Phạt là 5%. Hoa hồng là 1%."),
            (3, "Áo còn hàng (size M). Giá 180.000 đ. Anh gọi \"shop\". "),
            (2, "Dạ còn size L ạ. Dạ đúng rồi ạ!"),
            (2, "Anh lấy gói A. Gói này rẻ hơn."),
            (2, "Chọn A. Nếu không thì chọn B."),
            (2, "Có bút, vở, v.v. Anh cần thêm gì không?"),
            (2, "Chạy lệnh ls. Sau đó gửi mình kết quả."),
            (2, "Mình đã sửa a.rs. Bạn xem lại nhé."),
            (2, "Họp lúc 3 p.m. Nhớ đúng giờ nhé."),
            (3, "这个文件已经修改好了。请再试一次！谢谢"),
            // These go on.
            (1, "Nguyễn Văn A. đã gọi cho mình."),
            (1, "Bác sĩ J. K. Rowling và TS. Nguyễn Văn B. Minh cùng đến."),
            (1, "It works, e.g. in the U.S. and at Acme Inc. too."),
            (1, "Phiên bản 1.2.3 chạy trên Node 20.1 nhé"),
        ] {
            assert_eq!(count(t), n, "{t}: {:?}", sentences(t).into_iter().map(|r| &t[r]).collect::<Vec<_>>());
        }
    }

    #[test]
    fn languages_are_told_apart() {
        let vi = tongue("Mình đã sửa xong tệp `main.rs`. Bạn chạy lại nhé.");
        assert!(vi.vietnamese > 0 && vi.english == 0 && vi.other == 0, "{vi:?}");
        let en = tongue("I fixed the file. All the tests pass now.");
        assert!(en.english > 0 && en.vietnamese == 0, "{en:?}");
        let mixed = tongue("Mình đã 修改 tệp xong.");
        assert_eq!((mixed.other, mixed.sample.as_str()), (2, "修改"));
        assert!(tongue("Da sua xong tep, ban chay lai nhe.").vietnamese > 0, "typed without accents");
        let named = tongue("The invoice of Nguyễn Văn An is ready and it was sent to him.");
        assert!(named.english > 0 && named.vietnamese == 0, "{named:?}");
        assert_eq!(tongue("```\nthe code is here\n```\n`x`"), Tongue::default());
        // Names and titles are in no language, nor does a dish make a sentence Vietnamese.
        assert_eq!(tongue("The Godfather\nForrest Gump\nTrần Hưng Đạo"), Tongue::default());
        let dish = tongue("Your order of 2 Phở Bò is ready.");
        assert!(dish.english > 0 && dish.vietnamese == 0, "{dish:?}");
        for t in ["Your bánh mì order is ready.", "Bún chả, phở and bánh mì are popular dishes in Hà Nội.", "- Áo thun: 180,000 VND\n- Quần jean: 420,000 VND\nWhich one do you like?"] {
            assert_eq!(tongue(t).vietnamese, 0, "{t}");
        }
        for t in ["Dạ vâng ạ.", "Đã xong.", "Áo thun còn hàng", "Cảm ơn bạn"] {
            assert!(tongue(t).vietnamese > 0, "{t}");
        }
        assert!(tongue("Claro, puedo ayudarte con eso.").foreign > 0);
        let french = tongue("Votre commande est prête et nous sommes dans les temps.");
        assert!(french.foreign > 0 && french.vietnamese + french.english == 0, "{french:?}");
    }
}
