//! Which language an answer is in, and whether the user wants a text in
//! another one than the rule names.
//!
//! "Luôn trả lời bằng tiếng Việt." is about how PUNI talks. It stands in the
//! way of no English letter somebody asks for ("viết email tiếng Anh báo
//! khách …"), and nobody lifts it by asking to be talked to in English
//! ("please answer in English").

use super::super::checks::Lang;
use super::super::text::{self, bare, code_spans, item_mark, listed, other_script, without_code};
use super::Asked;

/// An answer in the wrong language.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Wrong {
    pub quote: String,
    /// By far the most of it is: no word or name that slipped in.
    pub clear: bool,
}

/// Looks at an answer for its language.
#[derive(Debug, Clone, Copy)]
pub(super) struct Judge {
    want: Lang,
    /// The user wants a text in another language: nothing is wrong then.
    pub lifted: bool,
    /// The user brought another script up, so words of it may stand there.
    raised: bool,
    /// They asked for commits, films, chapters: what is listed are names.
    titles: bool,
    /// The one language an answer is never in; every other will do.
    never: Option<Lang>,
}

impl Judge {
    pub fn new(asked: &Asked, want: Lang) -> Self {
        Self { want, lifted: asked.talk().any(|m| asks_for_other(m, want)), raised: asked.talk().any(|m| m.contains(other_script)), titles: names_things(asked.now, false), never: None }
    }

    /// "Không trả lời bằng tiếng Anh": who writes French is answered in French.
    pub fn never(asked: &Asked, lang: Lang) -> Self {
        let other = if lang == Lang::English { Lang::Vietnamese } else { Lang::English };
        Self { never: Some(lang), ..Self::new(asked, other) }
    }

    /// Most of what `reply` says is in the language that is never wanted.
    fn in_it(&self, lang: Lang, reply: &str) -> Option<Wrong> {
        let said = without_code(reply);
        let part = |t: &text::Tongue| match lang {
            Lang::Vietnamese => (t.vietnamese, t.english + t.foreign + t.other * 3),
            Lang::English => (t.english, t.vietnamese + t.labels + t.foreign + t.other * 3),
        };
        let t = text::tongue_of(&without_glosses(&said));
        let (it, rest) = part(&t);
        let (own, other) = part(&text::tongue_of(&without_glosses(&without_shown(&said, self.titles, self.want))));
        let quote = if lang == Lang::Vietnamese { t.first_vietnamese } else { t.first_english };
        (it > rest && own > other).then(|| Wrong { quote, clear: it > rest * 3 && it >= 20 })
    }

    /// What of `reply` is in another language.
    pub fn wrong(&self, reply: &str) -> Option<Wrong> {
        if self.lifted {
            return None;
        }
        if let Some(lang) = self.never {
            return self.in_it(lang, reply);
        }
        let said = without_code(reply);
        let t = text::tongue_of(&without_glosses(&said));
        let (right, first) = match self.want {
            Lang::Vietnamese => (t.vietnamese + t.labels, if t.english >= t.foreign { &t.first_english } else { &t.first_foreign }),
            Lang::English => (t.english, if t.vietnamese >= t.foreign { &t.first_vietnamese } else { &t.first_foreign }),
        };
        // A character of Chinese says as much as a few letters.
        let most = t.other * 3 > right * 2;
        if t.other >= 2 && (most || !self.raised) {
            return Some(Wrong { quote: t.sample, clear: most && t.other >= 4 });
        }
        let (right, other, much) = self.weigh(&t);
        if !much || other == 0 {
            return None;
        }
        // What is only shown is not said: a mail, an error, the titles of a
        // list. The answer is what stands around it.
        let own = text::tongue_of(&without_glosses(&without_shown(&said, self.titles, self.want)));
        let (says, else_, wrong) = self.weigh(&own);
        if says > 0 && own.other < 2 && !(wrong && else_ > 0) {
            return None;
        }
        Some(Wrong { quote: first.clone(), clear: other > right * 3 && other >= 20 })
    }

    /// The letters in the wanted language and in another one, and whether
    /// those are too many.
    fn weigh(&self, t: &text::Tongue) -> (usize, usize, bool) {
        match self.want {
            // A line of a log or a term does not make an answer English.
            Lang::Vietnamese => {
                let (right, other) = (t.vietnamese + t.labels, t.english + t.foreign);
                (right, other, other * 2 > right * 3)
            }
            Lang::English => (t.english, t.vietnamese + t.foreign, (t.vietnamese + t.foreign) * 3 > t.english),
        }
    }
}

/// Whether something is talked about that has a name or words of its own, and
/// not what there is to say of it. `heading`: these words lead a list, so what
/// they name is what stands there; in a question "file" or "lỗi" is only what
/// it is about.
fn names_things(text: &str, heading: bool) -> bool {
    const THINGS: &[&str] = &[
        "commit", "commits", "tiêu đề", "chương", "mục lục", "phim", "bài hát", "nhạc", "album", "truyện", "game", "nhánh", "branch", "branches", "changelog", "menu", "nút", "tùy chọn", "tùy chọn", "ví dụ", "mẫu câu", "từ vựng", "cụm từ", "bản gốc", "nguyên văn", "trích", "titles", "chapters", "movies", "films", "songs",
        "buttons", "examples", "phrases",
    ];
    const HEADED: &[&str] = &["test", "tests", "log", "lỗi", "cảnh báo", "sách", "issue", "issues", "file", "files", "tệp", "thư mục", "hàm", "thư viện", "errors", "warnings", "books", "functions", "libraries"];
    const SAID: &[&str] = &[
        "tóm tắt", "tóm lại", "ý chính", "điểm chính", "nhận xét", "đánh giá", "giải thích", "phân tích", "so sánh", "nguyên nhân", "lý do", "lí do", "kết luận", "ưu điểm", "nhược điểm", "cách", "hướng dẫn", "nội dung", "review", "summary", "summarize", "summarise", "explain", "compare", "analyze", "why", "how",
    ];
    let any = |list: &[&str]| list.iter().any(|w| text::mentions(text, w));
    (any(THINGS) || heading && any(HEADED)) && !any(SAID)
}

/// What programs print.
static PRINTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    // ("Note: the server …" is what somebody says, "note:" and "NOTE:" are not.)
    regex::Regex::new(concat!(
        r"(?i)^(?:(?:error|fatal|failed|caused by|(?-i:warning|WARNING|hint|HINT|note|NOTE|detail|DETAIL|info|INFO|debug|DEBUG))\b\s*(?:\[[^\]]*\])?\s*:",
        r"|npm (?:err!|warn)|[a-z_.]*(?:error|exception)\s*:|[a-z_.]+warning\s*:|at \S+ ?\(|traceback\b|\[?\d{4}-\d\d-\d\d[ t]\d\d:\d\d)"
    ))
    .expect("printed")
});

/// Whether an item of a list shows something and says nothing: "fix: handle
/// empty response", "should return 404 when the user does not exist", not "The
/// company grew by 12% this year".
fn shows(item: &str) -> bool {
    /// A statement without a capital is longer than a name.
    const NAME: usize = 14;
    let t = item.trim().trim_start_matches(['*', '_', '"', '“']);
    PRINTED.is_match(t) || !t.starts_with(char::is_uppercase) && t.split_whitespace().count() <= NAME
}

/// ... and says something although the list is one of names: a sentence with
/// its stop.
fn states(item: &str) -> bool {
    let t = item.trim().trim_end_matches(['*', '_']);
    t.ends_with(['.', '!', '?']) && t.split_whitespace().count() >= 6
}

/// `text` without what it only shows: quotations of any length, quoted lines,
/// what programs print, the way through a menu, what stands behind "lỗi:" or
/// "ghi:" as far as it is in another language than `want`, and the items of a
/// list of names (`titles`: that is what was asked for).
fn without_shown(text: &str, titles: bool, want: Lang) -> String {
    static LED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(.*\b(?:lỗi|ghi|viết|tiêu đề|log|trả về|error|says|reads|title|(?:máy|máy chủ|hệ thống|trình duyệt|chương trình|ứng dụng|app|windows|server|npm|git|cargo|nó) báo)):\s(.+)$").expect("led")
    });
    let own = |t: &str| {
        let t = text::tongue_of(t);
        if want == Lang::Vietnamese { t.vietnamese + t.labels > 0 } else { t.english > 0 }
    };
    // "Windows báo: The disk is almost full. Dọn ổ C là được."
    let behind = |c: &regex::Captures| format!("{} {}", &c[1], text::sentences(&c[2]).into_iter().find(|r| own(&c[2][r.clone()])).map_or("", |r| &c[2][r.start..]));
    static QUOTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#""[^"\n]*"|“[^”\n]*”|«[^»\n]*»|「[^」\n]*」"#).expect("quoted"));
    static MENU: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[A-Z][A-Za-z0-9&'-]*(?: [A-Za-z0-9&'-]+)*(?: (?:>|→|›) [A-Za-z0-9&'-]+(?: [A-Za-z0-9&'-]+)*)+\b").expect("menu"));
    let mut out = String::with_capacity(text.len());
    // Below a heading, and below one of names.
    let (mut headed, mut names) = (false, false);
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('>') || PRINTED.is_match(t) {
            out.push('\n');
            continue;
        }
        if let Some(m) = item_mark(line) {
            let item = &line[m.len()..];
            if headed && (names && !states(item) || shows(item)) {
                continue;
            }
        } else {
            headed = t.trim_end_matches(['*', '_']).ends_with([':', '：']);
            names = titles || names_things(t, true);
        }
        out.push_str(&LED.replace(&MENU.replace_all(&QUOTED.replace_all(line, " "), " "), behind));
        out.push('\n');
    }
    out
}

/// `text` without what only names or shows something of another language: short
/// words in brackets and quotation marks, `code`, addresses, and what stands
/// behind "là", "tên", "chữ" at the end of a clause.
fn without_glosses(text: &str) -> String {
    static MARKED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"https?://\S+|"([^"\n]*)"|“([^”\n]*)”|«([^»\n]*)»|「([^」\n]*)」|\(([^()\n]*)\)|\[([^\[\]\n]*)\]"#).expect("gloss"));
    let mut plain = String::with_capacity(text.len());
    for line in text.lines() {
        let mut at = 0;
        for r in code_spans(line) {
            plain.push_str(&line[at..r.start]);
            plain.push(' ');
            at = r.end;
        }
        plain.push_str(&line[at..]);
        plain.push('\n');
    }
    let without = MARKED.replace_all(&plain, |c: &regex::Captures| {
        // A whole sentence in quotation marks is said all the same.
        let inner = (1..7).find_map(|i| c.get(i)).map_or("", |m| m.as_str());
        let short = inner.split_whitespace().count() <= 8 && inner.chars().filter(|c| other_script(*c)).count() <= 24;
        if short { " ".to_string() } else { format!(" {inner} ") }
    });
    let mut out = String::with_capacity(without.len());
    for line in without.lines() {
        out.push_str(&without_named(line));
        out.push('\n');
    }
    // Nothing but quotations: they are the answer.
    let letters = |t: &str| t.chars().filter(|c| c.is_alphabetic()).count();
    if letters(&out) * 6 < letters(&plain) { plain } else { out }
}

/// A line without the words of another script that something is called by:
/// "Tên Hán Nôm của Hà Nội là 河內."
fn without_named(line: &str) -> String {
    const NAMING: &[&str] = &["là", "gọi", "tên", "chữ", "từ", "câu", "cụm", "của", "nghĩa", "viết", "đọc", "nhóm", "phim", "bài", "hát", "hán", "kanji", "tự", "called", "named", "word", "is"];
    if !line.contains(other_script) {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while let Some(at) = line[i..].find(other_script).map(|k| k + i) {
        out.push_str(&line[i..at]);
        let end = at + line[at..].char_indices().find(|(_, c)| !other_script(*c) && !matches!(c, ' ' | '・' | '·')).map_or(line.len() - at, |(k, _)| k);
        let before = out.trim_end();
        let named = before.ends_with([':', '：', '=', '→']) || NAMING.contains(&listed(before.rsplit(|c: char| !c.is_alphanumeric()).next().unwrap_or("")).as_str());
        let after = line[end..].trim_start();
        let closed = after.is_empty() || !after.starts_with(char::is_alphanumeric) || ["là", "nghĩa", "có nghĩa", "đọc", "phát âm", "means", "is"].iter().any(|w| after.strip_prefix(w).is_some_and(|r| !r.starts_with(char::is_alphanumeric)));
        if !(named && closed && !before.is_empty()) {
            out.push_str(&line[at..end]);
        } else {
            out.push(' ');
        }
        i = end;
    }
    out.push_str(&line[i..]);
    out
}

// --------------------------------------------------------- what is asked for

/// The words and marks of a message, to look for what it asks.
struct Words {
    list: Vec<String>,
    /// As they were typed: "Anh" is a country, "anh" a person.
    raw: Vec<String>,
    /// Typed with accents; without them "dich" stands for "dịch".
    marked: bool,
}

impl Words {
    fn new(text: &str) -> Self {
        static WORD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"[\w'’]+|[^\w\s]|\n"#).expect("word"));
        /// What somebody asks for stands before or behind what they pasted.
        const FRONT: usize = 3_000;
        const BACK: usize = 1_500;
        let at = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
        let long = text.len() > FRONT + BACK && text.chars().count() > FRONT + BACK;
        let ends = if long { [&text[..at(FRONT)], &text[at(text.chars().count() - BACK)..]] } else { [text, ""] };
        let raw: Vec<String> = ends.iter().flat_map(|t| WORD.find_iter(t)).map(|m| m.as_str().to_string()).collect();
        let list: Vec<String> = raw.iter().map(|w| listed(w)).collect();
        let marked = list.iter().any(|w| w.chars().any(|c| bare(c) != c));
        Self { list, raw, marked }
    }

    /// How many words it has, without the marks.
    fn count(&self) -> usize {
        self.list.iter().filter(|t| t.contains(char::is_alphanumeric)).count()
    }

    fn is(&self, i: usize, w: &str) -> bool {
        self.list.get(i).is_some_and(|t| t == w || !self.marked && w.chars().map(bare).eq(t.chars()))
    }

    /// How many words of the longest of `phrases` that begins at `i`.
    fn at(&self, i: usize, phrases: &[&str]) -> Option<usize> {
        phrases.iter().filter(|p| p.split(' ').enumerate().all(|(k, w)| self.is(i + k, w))).map(|p| p.split(' ').count()).max()
    }

    fn any(&self, r: std::ops::Range<usize>, phrases: &[&str]) -> bool {
        r.into_iter().any(|i| self.at(i, phrases).is_some())
    }

    /// The language named at `i`, as the two rules know it (`None`: neither),
    /// and how many words name it.
    fn language(&self, i: usize) -> Option<(Option<Lang>, usize)> {
        const VI: &[&str] = &["tiếng việt", "việt ngữ", "vietnamese"];
        const EN: &[&str] = &["tiếng anh", "tiếng mỹ", "anh ngữ", "anh văn", "english"];
        const OTHER: &[&str] = &[
            "tiếng trung", "tiếng hoa", "tiếng tàu", "tiếng nhật", "tiếng hàn", "tiếng pháp", "tiếng đức", "tiếng nga", "tiếng thái", "tiếng ý", "tiếng lào", "tiếng khmer", "tiếng campuchia", "tiếng tây ban nha", "tiếng bồ đào nha", "tiếng indo", "tiếng indonesia", "tiếng ả rập", "tiếng hindi",
            "tiếng latin", "tiếng nước ngoài", "hoa ngữ", "nhật ngữ", "hàn ngữ", "pháp văn", "chinese", "mandarin", "japanese", "korean", "french", "german", "spanish", "russian", "thai", "italian", "portuguese", "indonesian", "arabic", "song ngữ", "hai thứ tiếng", "2 thứ tiếng", "bilingual",
        ];
        // "tieng viet" is no "viết".
        self.at(i, VI).map(|n| (Some(Lang::Vietnamese), n)).or_else(|| self.at(i, EN).map(|n| (Some(Lang::English), n))).or_else(|| self.at(i, OTHER).map(|n| (None, n)))
    }

    /// Whether another language than `want` is named in `r`.
    fn names_other(&self, r: std::ops::Range<usize>, want: Lang) -> bool {
        r.into_iter().any(|i| self.language(i).is_some_and(|(l, _)| l != Some(want)))
    }

    /// The clauses: from stop to stop.
    fn clauses(&self) -> Vec<std::ops::Range<usize>> {
        let mut out = Vec::new();
        let mut from = 0;
        for (i, w) in self.list.iter().enumerate() {
            if matches!(w.as_str(), "." | ";" | "!" | "?" | "…" | "\n" | ":") {
                out.push(from..i);
                from = i + 1;
            }
        }
        out.push(from..self.list.len());
        out
    }
}

/// Things people write in a language of their own.
const TEXTS: &[&str] = &[
    "email", "mail", "e", "thư", "câu", "đoạn", "bài", "caption", "tên", "slogan", "tiêu đề", "tin", "tin nhắn", "lời", "mẫu", "kịch bản", "script", "cv", "resume", "đơn", "thông báo", "mô tả", "giới thiệu", "bản", "nội dung", "status", "stt", "post", "comment", "review", "quảng cáo", "thơ",
    "truyện", "hội thoại", "từ vựng", "ví dụ", "readme", "tài liệu", "phụ đề", "bình luận", "báo cáo", "luận", "message", "messages", "letter", "sentence", "sentences", "paragraph", "essay", "story", "poem", "name", "names", "title", "text", "description", "ad", "copy", "reply", "abstract",
    "summary", "tweet", "bio", "invitation", "announcement", "headline", "speech", "dialogue", "example", "examples", "words", "hợp đồng", "văn bản", "menu", "thực đơn", "poster", "banner", "brochure", "tờ rơi", "bài thuyết trình", "slide", "tagline", "website", "trang web", "landing page", "biển hiệu",
];

/// Whether a message wants a text in another language than `want`.
fn asks_for_other(message: &str, want: Lang) -> bool {
    let w = Words::new(message);
    let all = 0..w.list.len();
    let clauses = w.clauses();
    translates(&w, &clauses, want) || clauses.iter().any(|c| makes(&w, c.clone(), all.clone(), want) || teaches(&w, c.clone(), want) || names_a_text(&w, c.clone(), want))
}

/// "Mô tả sản phẩm bằng tiếng Anh cho Etsy", "tóm tắt bài này bằng tiếng Anh":
/// who names a language and does not speak of how PUNI talks wants a text in it.
/// Not "bạn có dạy tiếng Anh không" or "sách tiếng Anh giá bao nhiêu".
fn names_a_text(w: &Words, c: std::ops::Range<usize>, want: Lang) -> bool {
    const TALKS: &[&str] = &["trả lời", "nói", "nói chuyện", "trò chuyện", "chat", "giao tiếp", "phản hồi", "answer", "respond", "reply to me", "speak", "talk"];
    const GOODS: &[&str] = &["sách", "lớp", "khoá", "khóa", "gia sư", "trung tâm", "giáo viên", "dạy", "học", "khóa học", "phim", "biết", "giỏi", "phiên bản", "hỗ trợ", "cài", "giao diện", "book", "books", "class", "course", "teacher", "tutor", "support", "supports", "interface"];
    const ASKS: &[&str] = &["ở đâu", "chỗ nào", "bao nhiêu", "có không", "giá", "mua", "đặt mua", "where", "how much", "buy"];
    const MORE: &[&str] = &["tóm tắt", "giới thiệu", "mô tả", "liệt kê", "giải thích", "trình bày", "ghi", "đặt", "xin", "cần", "muốn", "cho mình", "cho em", "cho anh", "cho chị", "giúp", "hộ", "summarize", "summarise", "describe", "list", "explain", "need", "want", "please"];
    let named = c.clone().find(|i| w.language(*i).is_some_and(|(l, _)| l != Some(want)));
    let Some(at) = named else { return false };
    let by = at > c.start && w.at(at - 1, &["bằng", "in", "bản", "theo", "sang", "into"]).is_some();
    // "Tóm tắt bài báo tiếng Anh này": what lies there is in it.
    let there = w.language(at).is_some_and(|(_, n)| w.at(at + n, &["này", "đó", "kia", "ấy", "trên", "dưới", "sau", "đính kèm", "article", "text", "book", "page", "email above"]).is_some());
    if there && !by {
        return false;
    }
    // "Có … không": a question whether there is one.
    let whether = c.end > c.start && w.is(c.end - 1, "không") && w.any(c.clone(), &["có"]) && !w.any(c.clone(), &["được không"]);
    let made = w.any(c.clone(), TEXTS) || w.any(c.clone(), MORE);
    // ("Trả lời khách bằng tiếng Anh giúp mình": that is a text as well.)
    const TO: &[&str] = &["khách", "sếp", "đối tác", "email", "mail", "thư", "bình luận", "comment", "tin nhắn", "review", "họ", "người ta", "the customer", "the client", "this email", "this comment"];
    let talks = c.clone().any(|i| w.at(i, TALKS).is_some_and(|n| w.at(i + n, TO).is_none()));
    made && (by || w.any(c.start..at, TEXTS) || w.any(c.start..at, MORE)) && !whether && !talks && !w.any(c.clone(), GOODS) && !w.any(c, ASKS)
}

/// Whether `message` is written in `lang`; `None`: it says too little.
pub(super) fn written_in(message: &str, lang: Lang) -> Option<bool> {
    let t = text::tongue(message);
    let (vi, en, rest) = (t.vietnamese + t.labels, t.english, t.foreign + t.other * 3);
    if vi + en + rest < 4 {
        return None;
    }
    Some(match lang {
        Lang::Vietnamese => vi >= en + rest,
        Lang::English => en >= vi + rest,
    })
}

/// "Dịch câu này sang tiếng Anh", "translate this": but not "dịch vụ", "giao
/// dịch", "dịch bệnh", and not into the language of the rule.
fn translates(w: &Words, clauses: &[std::ops::Range<usize>], want: Lang) -> bool {
    const NOT_BEHIND: &[&str] = &["giao", "biên", "đại", "mùa", "chống", "vùng", "dung", "trận", "ổ", "kiểm", "miễn", "bệnh", "tình hình", "hết", "phòng", "huyết", "hậu", "đợt", "tâm", "có", "bùng"];
    const NOT_BEFORE: &[&str] = &["vụ", "bệnh", "tễ", "chuyển", "giả", "covid", "cúm", "sốt", "tả", "hạch", "lợn", "sởi", "đậu", "thuật", "mã", "tiết", "vị", "lý"];
    const ITS_OBJECT: &[&str] = &[
        "giúp", "hộ", "giùm", "dùm", "cho", "câu", "đoạn", "bài", "văn bản", "từ", "sang", "ra", "qua", "lại", "tiếp", "nốt", "tài liệu", "file", "tệp", "thư", "email", "cái", "cả", "toàn bộ", "hết", "bản", "nội dung", "tiếng", "đi", "nhé", "thử", "trang", "hợp đồng", "phụ đề", "lời", "tin", "sát",
        "nghĩa", "mấy", "những", "các", "tên", "phần", "chữ", "này", "\"", "“", "'", ":", "(",
    ];
    clauses.iter().enumerate().any(|(n, c)| {
        // "Dịch sang tiếng Anh: chào bạn": what is behind the colon belongs to it.
        let here = c.start..clauses.get(n + 1).filter(|_| w.list.get(c.end).is_some_and(|t| t == ":")).map_or(c.end, |c| c.end);
        c.clone().any(|i| {
            let verb = w.is(i, "dịch") && {
                let behind = i > 0 && NOT_BEHIND.iter().any(|p| { let n = p.split(' ').count(); n <= i && w.at(i - n, &[p]).is_some() });
                let target = c.clone().any(|k| k > i && w.at(k, &["sang", "ra", "qua", "thành", "về"]).is_some() && w.language(k + 1).is_some());
                !behind && w.at(i + 1, NOT_BEFORE).is_none() && (target || i + 1 >= here.end || w.at(i + 1, ITS_OBJECT).is_some())
            };
            // "chuyển đoạn này sang tiếng Anh", not "chuyển giao diện sang …".
            let turned = w.at(i, &["chuyển", "đổi"]).is_some() && w.any(i + 1..(i + 4).min(c.end), TEXTS) && c.clone().any(|k| k > i && w.at(k, &["sang", "ra", "qua", "thành"]).is_some() && w.language(k + 1).is_some());
            let turned = turned || w.at(i, &["convert", "turn", "put", "change"]).is_some() && c.clone().any(|k| k > i && w.at(k, &["to", "into"]).is_some() && w.language(k + 1).is_some());
            let english = w.at(i, &["translate", "translating"]).is_some() || w.is(i, "translation") && w.at(i + 1, &["service", "services", "agency", "company", "fee", "price", "prices"]).is_none() && w.any(c.start..i, &["give", "need", "want", "make", "write", "a", "the", "provide me"]);
            if !verb && !turned && !english {
                return false;
            }
            // Into which one; without a word on that, into another one.
            let into = here.clone().filter(|k| *k > i && w.at(*k, &["sang", "ra", "qua", "thành", "về", "to", "into", "in"]).is_some()).find_map(|k| w.language(k + 1));
            into.is_none_or(|(l, _)| l != Some(want))
        })
    })
}

/// "Viết email tiếng Anh …", "đặt tên tiếng Anh cho quán", "write a caption in
/// English", "soạn thư cho khách người Mỹ", "caption tiếng Anh cho ảnh biển",
/// "luyện nói tiếng Anh với mình".
fn makes(w: &Words, c: std::ops::Range<usize>, all: std::ops::Range<usize>, want: Lang) -> bool {
    const MAKE: &[&str] = &[
        "viết", "soạn", "tạo", "gợi ý", "làm", "sửa", "rút gọn", "chỉnh", "thêm", "nghĩ", "sáng tác", "biên soạn", "kiểm tra", "write", "draft", "compose", "make", "give", "rewrite", "shorten", "create", "generate", "suggest", "fix", "correct", "proofread", "polish", "improve", "prepare",
    ];
    // "Đặt mua sách tiếng Anh" and "cho hỏi lớp tiếng Anh" ask for no text.
    const NAMED: &[&str] = &["tên", "câu", "tiêu đề", "slogan", "caption", "lời", "nickname"];
    const PEOPLE: &[&str] = &["khách", "sếp", "đối tác", "người", "bạn", "ông", "bà", "cô", "thầy", "giáo sư", "đồng nghiệp", "team", "công ty", "customer", "client", "boss", "partner", "colleague"];
    let foreigner = |i: usize| {
        const LANDS: &[&str] = &["mỹ", "tây", "nước ngoài", "nhật", "nhật bản", "hàn", "hàn quốc", "trung quốc", "pháp", "đức", "nga", "úc", "canada", "singapore", "ấn độ", "quốc tế", "ngoại quốc", "hà lan", "nước anh", "anh quốc"];
        w.at(i, PEOPLE).is_some_and(|n| w.at(i + n, LANDS).is_some() || w.raw.get(i + n).is_some_and(|r| r == "Anh")) || w.at(i, &["american", "foreign", "foreigner", "japanese", "korean", "chinese", "british"]).is_some()
    };
    let abroad = want == Lang::Vietnamese && c.clone().any(foreigner);
    if !w.names_other(c.clone(), want) && !abroad {
        return false;
    }
    let text = |r: std::ops::Range<usize>| r.into_iter().any(|i| w.at(i, TEXTS).is_some());
    // Nothing but the text itself, not one that is there: "email tiếng Anh này".
    let wanted = w.at(c.start, TEXTS).and_then(|n| w.language(c.start + n).filter(|(l, _)| *l != Some(want)).map(|(_, m)| c.start + n + m)).is_some_and(|k| w.at(k, &["này", "đó", "kia", "ấy", "trên", "dưới"]).is_none());
    let practice = w.any(c.clone(), &["luyện nói", "luyện giao tiếp", "luyện hội thoại", "luyện phỏng vấn", "đóng vai", "role play", "roleplay", "practice"]) && !w.any(c.clone(), &["ở đâu", "chỗ nào", "không", "bao nhiêu", "lớp", "khóa", "trung tâm", "where", "how much"]);
    wanted || practice || c.clone().any(|i| {
        let made = w.at(i, MAKE).is_some() && text(all.clone());
        let named = w.is(i, "đặt") && w.at(i + 1, NAMED).is_some();
        // "cho (mình) 5 câu tiếng Anh", "cho xin caption tiếng Anh", "dạy mình 5
        // từ tiếng Anh": not "bạn có dạy tiếng Anh không?".
        let given = w.at(i, &["cho", "dạy"]).is_some() && {
            let mut k = i + 1;
            while w.at(k, &["mình", "tôi", "em", "anh", "chị", "tớ", "tui", "xin", "me"]).is_some() {
                k += 1;
            }
            w.at(k, TEXTS).is_some() || (w.at(k + 1, TEXTS).is_some() || w.is(k + 1, "từ")) && w.list.get(k).is_some_and(|t| t.chars().all(|c| c.is_ascii_digit()) || w.at(k, &["một", "hai", "ba", "bốn", "năm", "vài", "mấy", "thêm"]).is_some())
        };
        // "Trả lời khách bằng tiếng Anh giúp mình": a text for somebody else.
        let sent = w.at(i, &["trả lời", "nhắn", "nhắn lại", "gửi", "reply to", "respond to"]).is_some_and(|n| {
            let k = i + n + w.at(i + n, &["cho", "lại", "the", "this", "that", "my", "a"]).unwrap_or(0);
            w.at(k, &["email", "thư", "mail", "khách", "tin nhắn", "comment", "bình luận", "review", "đánh giá", "ông", "bà", "sếp", "đối tác", "họ", "letter", "message", "customer", "client", "boss", "him", "her", "them"]).is_some()
        });
        made || named || given || sent
    })
}

/// "Cho 5 câu ví dụ thì hiện tại hoàn thành", "cảm ơn tiếng Nga nói thế nào".
fn teaches(w: &Words, c: std::ops::Range<usize>, want: Lang) -> bool {
    const TENSES: &[&str] = &["thì hiện tại", "thì quá khứ", "thì tương lai", "present simple", "present continuous", "present perfect", "present tense", "past simple", "past continuous", "past perfect", "past tense", "future tense", "future simple", "từ vựng"];
    const SAID: &[&str] = &["nói thế nào", "nói sao", "nói như thế nào", "viết thế nào", "viết sao", "đọc thế nào", "đọc sao", "gọi là gì", "gọi thế nào", "là gì", "nghĩa là gì", "how do you say", "how do i say", "how to say", "how would you say"];
    let sentences = c.clone().any(|i| w.at(i, &["đặt câu", "câu ví dụ", "ví dụ"]).is_some() || w.is(i, "đặt") && w.is(i + 2, "câu"));
    let example = sentences && w.any(c.clone(), &["với từ", "dùng từ", "có từ", "với cụm", "cấu trúc", "using the word", "with the word"]);
    w.any(c.clone(), TENSES) || example || w.names_other(c.clone(), want) && w.any(c, SAID)
}

/// Words about a text that is there already.
const REFINES: &[&str] = &[
    "ngắn hơn", "dài hơn", "gọn hơn", "vui hơn", "trang trọng hơn", "lịch sự hơn", "thân mật hơn", "nhẹ nhàng hơn", "tự nhiên hơn", "hay hơn", "rõ hơn", "đơn giản hơn", "chuyên nghiệp hơn", "ấm áp hơn", "mạnh hơn", "hài hơn", "nghiêm túc hơn", "bớt trang trọng", "viết lại", "sửa lại",
    "làm lại", "soạn lại", "thử lại", "lại đi", "rút gọn", "ngắn gọn", "ngắn lại", "thêm", "bớt", "bỏ", "đổi", "thay", "sửa", "chỉnh", "tiếp", "câu khác", "bản khác", "cách khác", "cái khác", "nữa", "giữ nguyên", "phiên bản", "shorter", "longer", "again", "another", "more", "less", "formal",
    "casual", "tone", "redo", "rewrite", "polish", "fix", "change", "remove", "add", "replace", "shorten", "expand", "version", "instead",
];

/// Whether a message only wants the text before it changed: "ngắn hơn giúp
/// mình", "đổi thứ Sáu thành thứ Bảy", "make it shorter".
pub(super) fn refines(message: &str) -> bool {
    let w = Words::new(message);
    w.count() <= 40 && w.any(0..w.list.len(), REFINES)
}

/// Whether a message only goes on about what was asked before: it changes the
/// text, or adds a few words to the wish ("khách tên John, giao thứ Sáu").
pub(super) fn goes_on(message: &str) -> bool {
    const ASKS: &[&str] = &[
        "?", "gì", "nào", "sao", "bao nhiêu", "mấy", "đâu", "ai", "bao giờ", "bao lâu", "khi nào", "thế nào", "có phải", "không ạ", "được không", "what", "which", "how", "when", "where", "who", "why", "does", "is", "are", "can", "do",
    ];
    const SMALL_TALK: &[&str] = &[
        "cảm", "ơn", "cám", "ok", "oke", "okay", "okie", "tốt", "lắm", "rồi", "hay", "quá", "tuyệt", "vời", "đẹp", "chuẩn", "chào", "xin", "bạn", "em", "anh", "chị", "mình", "nhé", "nha", "ạ", "vâng", "dạ", "ừ", "được", "xong", "good", "great", "nice", "thanks", "thank", "you", "hi", "hello", "bye", "tạm",
        "biệt", "perfect", "yes", "no", "hey", "nhiều", "so", "much",
    ];
    /// What begins another piece of work.
    const BEGINS: &[&str] = &["mở", "chạy", "tìm", "kiểm tra", "xem", "đọc", "tạo", "xóa", "cài", "gửi", "nhắc", "đặt", "tính", "giải thích", "so sánh", "open", "run", "find", "check", "read", "create", "delete", "install", "send", "remind", "explain", "compare", "search"];
    let w = Words::new(message);
    let all = 0..w.list.len();
    let words = w.count();
    // A message that names a language says itself what it wants.
    if words == 0 || all.clone().any(|i| w.language(i).is_some()) {
        return false;
    }
    if words <= 40 && w.any(all.clone(), REFINES) {
        return true;
    }
    let small = all.clone().filter(|i| w.list[*i].chars().any(char::is_alphanumeric)).all(|i| w.at(i, SMALL_TALK).is_some());
    words <= 12 && !small && !w.any(0..1, BEGINS) && !w.any(all, ASKS)
}
