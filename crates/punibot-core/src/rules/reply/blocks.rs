//! What an answer is made of: paragraphs, lists, tables and code. How long it
//! is, and what of it can go so that the rest still reads right: a list or a
//! table goes with the line that introduces it, and code is kept or dropped
//! as a whole, never cut inside.

use std::ops::Range;

use super::super::checks::Unit;
use super::super::text::{self, cells, indent_of, sentences, Part};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shape {
    Text,
    List,
    Table,
    Code,
}

/// Whole lines of an answer that belong together.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Block {
    pub shape: Shape,
    pub range: Range<usize>,
}

/// A line that only opens what stands below it.
pub(super) fn introduces(line: &str) -> bool {
    line.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '_' | '`')).ends_with([':', '：'])
}

/// ... or a heading.
fn announces(line: &str) -> bool {
    introduces(line) || line.trim_start().starts_with('#')
}

/// A row of a table that was made plain text ("Áo thun – 180.000 đ"): how many
/// cells it has.
fn plain_row(line: &str) -> Option<usize> {
    let n = line.matches(" – ").count();
    (n > 0 && !line.trim_end().ends_with(['.', '!', '?', '…', ':'])).then_some(n)
}

/// The blocks of `text`, in their order.
pub(super) fn blocks(text: &str) -> Vec<Block> {
    let lines = text::parts(text);
    let mut out: Vec<Block> = Vec::new();
    // An empty line has come since the last block.
    let mut gap = true;
    let mut fenced = false;
    for (i, (r, part)) in lines.iter().enumerate() {
        let line = &text[r.clone()];
        let last = out.last().map(|b| b.shape);
        let deep = indent_of(line) >= 2;
        let row = plain_row(line);
        let shape = match part {
            Part::Blank => {
                gap = true;
                continue;
            }
            Part::Fence => {
                fenced = !fenced;
                // Code inside a list item belongs to the list.
                let inside = last == Some(Shape::List) && (deep || !fenced);
                gap = fenced && !inside;
                if inside { Shape::List } else { Shape::Code }
            }
            Part::Code if fenced => {
                gap = false;
                if last == Some(Shape::List) { Shape::List } else { Shape::Code }
            }
            Part::Code => {
                // Code without a block goes on over empty lines.
                gap &= last != Some(Shape::Code);
                Shape::Code
            }
            Part::Row | Part::Ruler => Shape::Table,
            Part::Item => {
                gap &= last != Some(Shape::List);
                Shape::List
            }
            Part::Unsure | Part::Text => {
                let near = |k: Option<usize>| k.and_then(|k| lines.get(k)).is_some_and(|(r, p)| *p == Part::Text && row.is_some() && plain_row(&text[r.clone()]) == row);
                if last == Some(Shape::List) && deep {
                    gap = false;
                    Shape::List
                } else if near(i.checked_sub(1)) || near(Some(i + 1)) {
                    Shape::Table
                } else {
                    Shape::Text
                }
            }
        };
        match out.last_mut().filter(|b| b.shape == shape && !gap) {
            Some(b) => b.range.end = r.end,
            None => out.push(Block { shape, range: r.clone() }),
        }
        gap = false;
    }
    out
}

/// Whether `text` ends in prose, not in a list, a table or code.
pub(super) fn ends_in_words(text: &str) -> bool {
    blocks(text).last().is_none_or(|b| b.shape == Shape::Text)
}

/// A piece of an answer that can go, and how much it counts.
struct Step {
    range: Range<usize>,
    shape: Shape,
    counts: usize,
}

/// How many sentences a list has: one, and what its items say beyond their
/// first.
fn list_sentences(text: &str) -> usize {
    1 + text::parts(text)
        .iter()
        .filter(|(_, p)| !matches!(p, Part::Code | Part::Fence))
        .map(|(r, _)| {
            let line = &text[r.clone()];
            sentences(&line[text::item_mark(line).map_or(0, str::len)..]).len().saturating_sub(1)
        })
        .sum::<usize>()
}

/// The pieces of `text` counted in `unit`. `code`: code counts too.
fn steps(text: &str, unit: Unit, code: bool) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    let mut before = 0;
    let mut introduced = false;
    for b in blocks(text) {
        let slice = &text[b.range.clone()];
        let bare = b.shape == Shape::Code && !code;
        // Words and characters: what stands between the pieces counts with
        // the one behind it.
        let mut measure = |r: &Range<usize>| {
            let from = std::mem::replace(&mut before, r.end);
            match unit {
                _ if bare => 0,
                Unit::Words => text::words(&text[from..r.end]),
                _ => text[from..r.end].chars().count() - if from == 0 { text[..r.end].chars().take_while(|c| c.is_whitespace()).count() } else { 0 },
            }
        };
        let lines = |t: &str| text::parts(t).iter().filter(|(_, p)| !matches!(p, Part::Blank | Part::Ruler) && (code || !matches!(p, Part::Code | Part::Fence))).count();
        if b.shape != Shape::Text {
            let counts = match unit {
                Unit::Words | Unit::Characters => measure(&b.range),
                Unit::Lines => lines(slice),
                _ if b.shape == Shape::Code => 0,
                Unit::Sentences if b.shape == Shape::List => list_sentences(slice),
                Unit::Sentences => 1,
                // A list belongs to the paragraph that introduces it.
                Unit::Paragraphs => usize::from(!introduced),
            };
            introduced = false;
            out.push(Step { range: b.range, shape: b.shape, counts });
            continue;
        }
        introduced = introduces(slice);
        let at = b.range.start;
        let pieces: Vec<Range<usize>> = match unit {
            Unit::Paragraphs => vec![0..slice.len()],
            Unit::Lines => text::parts(slice).into_iter().map(|(r, _)| r).filter(|r| !slice[r.clone()].trim().is_empty()).collect(),
            _ => sentences(slice),
        };
        for p in pieces {
            let range = at + p.start..at + p.end;
            let counts = if matches!(unit, Unit::Words | Unit::Characters) { measure(&range) } else { 1 };
            out.push(Step { range, shape: Shape::Text, counts });
        }
    }
    out
}

/// How long `text` is. A list or a table is one sentence, and what its items
/// say beyond their first; code is none, and is left out altogether when the
/// rule says so.
pub(super) fn length(text: &str, unit: Unit, code: bool) -> usize {
    match unit {
        Unit::Characters if code => text.trim().chars().count(),
        Unit::Words if code => text::words(text),
        _ => steps(text, unit, code).iter().map(|s| s.counts).sum(),
    }
}

/// An answer made shorter.
pub(super) struct Cut {
    pub text: String,
    /// Only plain sentences at the end had to go.
    pub plain: bool,
    /// What is left is still too long: code or a table nobody would want half.
    pub over: bool,
}

/// `text` brought to `n` of `unit`: whole sentences, lines or paragraphs from
/// its beginning, whole lists, tables and pieces of code.
pub(super) fn shorten(text: &str, n: usize, unit: Unit, code: bool) -> Cut {
    let list = steps(text, unit, code);
    let mut used = 0;
    let mut fit = list.iter().take_while(|s| {
        used += s.counts;
        used <= n
    }).count();
    if fit == list.len() {
        return Cut { text: text.to_string(), plain: true, over: false };
    }
    let plain = list[fit..].iter().all(|s| s.shape == Shape::Text);
    let too_long = fit;
    // What is left must not end in a line that announces what is gone.
    let opens = |s: &Step| {
        let t = &text[s.range.clone()];
        s.shape == Shape::Text && announces(t)
    };
    while fit > 0 && opens(&list[fit - 1]) {
        fit -= 1;
    }
    if fit > 0 {
        return Cut { text: text[..list[fit - 1].range.end].trim_end().to_string(), plain, over: false };
    }
    let first = &list[too_long];
    if first.shape != Shape::Text {
        // Nothing but its introduction stands before it: it is the answer.
        return Cut { text: text[..first.range.end].trim_end().to_string(), plain: false, over: true };
    }
    if !matches!(unit, Unit::Words | Unit::Characters) {
        // Only an announcement fits: what it announces says more.
        let from = list.iter().position(|s| !opens(s)).unwrap_or(0);
        let to = list[from..].iter().take(n.max(1)).take_while(|s| s.shape == Shape::Text).last().map_or(list[from].range.end, |s| s.range.end);
        return Cut { text: text[list[from].range.start..to].to_string(), plain: false, over: false };
    }
    // One sentence that is too long by itself: whole words of it.
    let mut out = String::new();
    for w in text.trim_start().split_inclusive(char::is_whitespace) {
        let more = format!("{out}{w}");
        if length(&more, unit, true) + usize::from(unit == Unit::Characters) > n {
            break;
        }
        out = more;
    }
    Cut { text: format!("{}…", out.trim_end()), plain: false, over: false }
}

/// Whether sentences at the end of an answer are courtesies and nothing else:
/// "Cần gì anh cứ nhắn em nhé.", "Chúc anh một ngày vui." What names a figure, a
/// fault or something to mind is none, however politely it begins.
pub(super) fn is_courtesy(text: &str) -> bool {
    const BEGIN: &[&str] = &[
        "cảm ơn", "cám ơn", "xin cảm ơn", "em cảm ơn", "mình cảm ơn", "shop cảm ơn", "bên em cảm ơn", "chúc", "rất vui", "mình rất vui", "em rất vui", "rất hân hạnh", "hẹn gặp", "trân trọng", "thân mến", "hy vọng", "hi vọng", "thank", "thanks", "i hope", "hope this", "have a nice", "have a great", "best regards",
        "kind regards", "sincerely", "good luck", "glad to",
    ];
    const OFFER: &[&str] = &["sẵn sàng hỗ trợ", "sẵn sàng giúp", "giúp gì thêm", "giúp thêm gì", "cần thêm gì", "cần gì thêm", "thêm gì không", "gì nữa không", "feel free", "happy to help", "just ask", "anything else"];
    // These offer something only together with "whatever it is" ...
    const CALL: &[&str] = &["cứ nhắn", "cứ hỏi", "cứ nói", "cứ bảo", "cứ báo", "cứ gọi", "nhắn em", "nhắn mình", "nhắn shop", "báo em", "báo mình", "nói mình", "hỏi mình", "hỏi em", "let me know"];
    const WHATEVER: &[&str] = &["cần gì", "có gì", "gì thêm", "thêm gì", "gì nữa", "nếu cần", "khi cần", "lúc nào cần", "cần hỗ trợ", "cần giúp", "cần thêm", "thắc mắc", "câu hỏi", "bất cứ", "bất kỳ", "anything", "any questions", "any question", "need help", "need more"];
    // ... and what asks for something is none: "Bạn gửi lại file rồi báo mình để
    // mình làm tiếp nhé."
    const ASKS: &[&str] = &[
        "gửi", "tải", "đính kèm", "cung cấp", "xác nhận", "chọn", "điền", "đặt cọc", "chuyển khoản", "thanh toán", "cho em xin", "cho mình xin", "đăng nhập", "bấm", "mở", "chạy", "cài", "thử", "kiểm tra", "xem lại", "send", "upload", "attach", "confirm", "choose", "provide", "reply with", "run", "install", "sign", "pay",
    ];
    const FOR_US: &[&str] = &["để em", "để mình", "để shop", "để bên em", "để bên mình", "so i can", "so that i can"];
    const HELPS: &[&str] = &["hỗ trợ", "giúp", "tư vấn", "giải đáp", "help"];
    const WEIGHS: &[&str] = &[
        "nhưng", "tuy nhiên", "riêng", "lưu ý", "chú ý", "trừ", "chưa", "lỗi", "hỏng", "trượt", "sai", "thiếu", "mất", "phải", "trước khi", "sau khi", "hạn", "đừng", "không được", "but", "however", "except", "unless", "yet", "failed", "fails", "error", "errors", "missing", "must", "before", "after", "note", "don't", "not",
    ];
    sentences(text).into_iter().all(|r| {
        let s = &text[r];
        let low = text::one_spelling(s.trim_start_matches(|c: char| !c.is_alphanumeric()));
        let low = low.strip_prefix("dạ").map_or(low.as_str(), |t| t.trim_start_matches([',', ' ']));
        let begins = |w: &&str| low.strip_prefix(&text::one_spelling(w)).is_some_and(|rest| !rest.starts_with(char::is_alphanumeric));
        let holds = |list: &[&str]| list.iter().any(|w| text::mentions(s, w));
        // "Nếu cần thì nhắn em địa chỉ": behind these stands what is wanted.
        let words: Vec<&str> = low.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let wants = words.windows(3).any(|w| {
            matches!(w[0], "nhắn" | "báo" | "nói" | "hỏi") && matches!(w[1], "em" | "mình" | "shop" | "tôi") && !matches!(w[2], "nhé" | "nha" | "nhá" | "ạ" | "để" | "bất" | "ngay" | "qua" | "lúc" | "khi" | "thêm" | "với" | "sớm" | "liền" | "hoặc" | "luôn" | "nếu" | "là" | "trực")
        });
        let asks = holds(ASKS) && !holds(&["đã gửi", "đã chọn", "đã cung cấp", "đã thanh toán"]) || holds(FOR_US) && !holds(HELPS) || wants;
        let polite = BEGIN.iter().any(begins) || holds(OFFER) || holds(CALL) && holds(WHATEVER);
        polite && !asks && s.split_whitespace().count() <= 25 && !s.contains(|c: char| c.is_ascii_digit()) && !WEIGHS.iter().any(|w| text::mentions(s, w))
    })
}

/// Whether a sentence hangs on the one before it: without that one it says
/// something else ("Đây là dấu hiệu lừa đảo.", "Trừ khi …", "But …").
fn leans(sentence: &str) -> bool {
    const STARTS: &[&str] = &[
        "đây là", "đó là", "đó chính", "điều này", "điều đó", "việc này", "việc đó", "cái này", "nó", "trừ", "ngoại trừ", "nhưng", "tuy nhiên", "tuy vậy", "vì vậy", "vì thế", "do đó", "bởi vậy", "bởi vì", "ngược lại", "nếu không", "có, ", "không, ", "đúng vậy", "this", "that", "it", "these",
        "those", "they", "but", "however", "so, ", "therefore", "because", "except", "unless", "otherwise", "yes, ", "no, ", "which",
    ];
    let low = text::one_spelling(sentence.trim_start_matches(|c: char| !c.is_alphanumeric()));
    !introduces(sentence) && STARTS.iter().any(|w| low.strip_prefix(&text::one_spelling(w)).is_some_and(|r| w.ends_with(' ') || !r.starts_with(char::is_alphanumeric)))
}

/// `text` without what `bad` finds fault with: sentences with those that hang
/// on them, items with what stands below them, rows, and code as a whole. What
/// introduces a list goes with the list. `bad` gets a piece behind the line
/// that governs it, for "Khách mới: 30%" is a discount only under "Giảm giá:".
pub(super) fn without_bad(text: &str, bad: &dyn Fn(&str) -> bool) -> String {
    let list = blocks(text);
    // What is left of each block.
    let mut left: Vec<String> = Vec::with_capacity(list.len());
    // The last line of prose, whether it only announces what comes ("Giảm
    // giá:", not "Bên em đang có ưu đãi ạ."), and whether it went.
    let (mut head, mut opens, mut head_gone) = (String::new(), false, false);
    for (i, b) in list.iter().enumerate() {
        let slice = &text[b.range.clone()];
        let under = |t: &str| if head.is_empty() { bad(t) } else { bad(t) || !bad(&head) && bad(&format!("{head}\n{t}")) };
        match b.shape {
            Shape::Text => {
                let kept = kept_sentences(slice, bad);
                let last = slice.lines().last().unwrap_or("");
                let governs = list.get(i + 1).is_some_and(|b| b.shape != Shape::Text);
                head = if governs { last.to_string() } else { String::new() };
                opens = governs && announces(last);
                head_gone = opens && !announces(kept.lines().last().unwrap_or(""));
                left.push(kept);
                continue;
            }
            _ if head_gone => left.push(String::new()),
            Shape::Code => left.push(if under(slice) { String::new() } else { slice.to_string() }),
            Shape::List => left.push(kept_items(slice, &under)),
            Shape::Table => left.push(kept_rows(slice, &under)),
        }
        // Nothing is left to introduce.
        if left.last().is_some_and(|l| l.trim().is_empty()) && opens && !head_gone {
            if let Some(t) = left.get_mut(i.saturating_sub(1)) {
                let keep = t.trim_end().rfind('\n').unwrap_or(0);
                let line = &t[keep..];
                let last = sentences(line).last().map_or(0, |r| r.start);
                *t = t[..keep + last].trim_end().to_string();
            }
        }
        (head, opens, head_gone) = (String::new(), false, false);
    }
    // As far apart as the blocks were.
    let mut out = String::new();
    let mut end = 0;
    for (b, l) in list.iter().zip(&left) {
        if !l.trim().is_empty() {
            if !out.is_empty() {
                out.push_str(if text[end..b.range.start].matches('\n').count() > 1 { "\n\n" } else { "\n" });
            }
            out.push_str(l);
        }
        end = b.range.end;
    }
    out.trim().to_string()
}

/// `text` without the lines `bad` finds fault with only among the others: that "- Giảm
/// 25% cho mẫu cũ" is an offer the rest of the answer tells, by what it sells. `None`:
/// no such line is found, or without it the text is no better.
pub(super) fn without_bad_lines(text: &str, bad: &dyn Fn(&str) -> bool) -> Option<String> {
    /// Each of them is looked at in the whole answer, so not too many.
    const MOST: usize = 20;
    const SHARE: [char; 2] = ['%', '％'];
    fn words(line: &str) -> &str {
        line[text::item_mark(line).map_or(0, str::len)..].trim()
    }
    let lines: Vec<&str> = text.split('\n').collect();
    // As it stands, and the others without their figures.
    let alone = |i: &usize| bad(&lines.iter().enumerate().map(|(k, l)| if k == *i { l.to_string() } else { l.replace(SHARE, " ") }).collect::<Vec<_>>().join("\n"));
    let shares: Vec<usize> = (0..lines.len()).filter(|i| lines[*i].contains(SHARE)).collect();
    if shares.len() > MOST {
        return None;
    }
    let found: Vec<usize> = shares.into_iter().filter(alone).collect();
    let without = |gone: &[usize]| {
        let gone: Vec<&str> = gone.iter().map(|i| words(lines[*i])).collect();
        let hit = |t: &str| t.split('\n').map(words).any(|t| t.contains(SHARE) && gone.iter().any(|g| *g == t || sentences(g).into_iter().any(|r| g[r].trim() == t)));
        Some(without_bad(text, &hit)).filter(|t| !bad(t))
    };
    found.iter().find_map(|i| without(&[*i])).or_else(|| without(&found))
}

/// A paragraph without its bad sentences and those that hang on them. A
/// sentence is looked at with the one before it too: "Bên em đang giảm giá ạ.
/// Mức cao nhất là 30%."
fn kept_sentences(text: &str, bad: &dyn Fn(&str) -> bool) -> String {
    if !bad(text) {
        return text.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let (mut gone, mut before) = (false, "");
    for line in text.split('\n') {
        let mut kept: Vec<&str> = Vec::new();
        for r in sentences(line) {
            let s = &line[r];
            gone = bad(s) || gone && leans(s) || !before.is_empty() && bad(&format!("{before} {s}"));
            before = if gone { "" } else { s };
            if !gone {
                kept.push(s);
            }
        }
        if !kept.is_empty() {
            out.push(kept.join(" "));
        }
    }
    out.join("\n")
}

/// A list without its bad items and what stands below them.
fn kept_items(text: &str, bad: &dyn Fn(&str) -> bool) -> String {
    let mut out: Vec<String> = Vec::new();
    // Below an item that went: how far in it stood.
    let mut below: Option<usize> = None;
    for line in text.split('\n') {
        let deep = indent_of(line);
        if below.is_some_and(|d| line.trim().is_empty() || deep > d) {
            continue;
        }
        below = None;
        if !bad(line) {
            out.push(line.to_string());
            continue;
        }
        let mark = text::item_mark(line).unwrap_or(&line[..line.len() - line.trim_start().len()]);
        let words = &line[mark.len()..];
        let kept = if introduces(line) { String::new() } else { kept_sentences(words, bad) };
        if kept.trim().is_empty() || bad(&kept) {
            below = Some(deep);
        } else {
            out.push(format!("{mark}{kept}"));
        }
    }
    out.join("\n").trim_end().to_string()
}

/// A table without its bad rows, or nothing when its head is bad or no row is
/// left.
fn kept_rows(text: &str, bad: &dyn Fn(&str) -> bool) -> String {
    let mut lines = text.split('\n');
    let head = lines.next().unwrap_or("");
    if bad(head) {
        return String::new();
    }
    let ruled = |l: &str| cells(l).iter().all(|c| !c.is_empty() && c.chars().all(|c| matches!(c, '-' | ':')));
    let mut out = vec![head];
    let mut rows = 0;
    for l in lines {
        if ruled(l) {
            out.push(l);
        } else if !bad(l) && !bad(&format!("{head}\n{l}")) {
            out.push(l);
            rows += 1;
        }
    }
    if rows == 0 { String::new() } else { out.join("\n") }
}
