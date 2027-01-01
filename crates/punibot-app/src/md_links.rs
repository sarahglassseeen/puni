//! What the markdown viewer cannot draw as it stands, put right before it is
//! drawn (what is stored and copied stays as it was written).
//!
//! Addresses written bare (`https://…`) as links: the viewer knows only
//! `[name](address)` and `<address>`, so a bare one is put into `<…>`. Code,
//! links and HTML stay as they are. And tables out of quotes ([`tables_out`]).

use std::borrow::Cow;

use crate::md_tail::{autolink_end, bare_url_end, cells, closes_fence, dest_end, is_delimiter_row, is_rule_line, lines, list_marker, opens_fence, run_len, Fence, Line};

/// An answer or a plan as the viewer can draw it.
#[must_use]
pub fn drawable(text: &str) -> Cow<'_, str> {
    match tables_out(text) {
        Cow::Borrowed(t) => with_links(t),
        Cow::Owned(t) => Cow::Owned(with_links(&t).into_owned()),
    }
}

/// A line of a quote.
#[derive(Clone, Copy)]
struct Quoted<'a> {
    /// What stands in front of its marks: blanks, or the marks of list items.
    lead: &'a str,
    /// How many quotes deep it is.
    deep: usize,
    /// What it says.
    words: &'a str,
}

/// `column`: where the text of the list item begins that the line may be in.
/// Four blanks more than that are code.
fn quoted(line: &str, column: usize) -> Option<Quoted<'_>> {
    let mut at = line.len() - line.trim_start().len();
    let wide: usize = line[..at].chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
    if wide > column + 3 {
        return None;
    }
    at += items(&line[at..]);
    let n = quote_len(&line[at..]);
    let (lead, rest) = line.split_at(at);
    (n > 0).then(|| Quoted { lead, deep: rest[..n].matches('>').count(), words: rest[n..].trim() })
}

/// How much of a line the marks of the list items take that begin with it.
fn items(line: &str) -> usize {
    let mut n = 0;
    while let Some(m) = list_marker(&line[n..]).filter(|_| !is_rule_line(&line[n..])) {
        n += m;
    }
    n
}

/// Takes tables out of the quotes they stand in; in front of one and behind it
/// the quote goes on. The viewer (egui_commonmark 0.27) draws the cells of such a
/// table as running text, and then nothing of all that follows the quote.
fn tables_out(s: &str) -> Cow<'_, str> {
    if !s.contains('>') || !s.contains('|') {
        return Cow::Borrowed(s);
    }
    let all: Vec<Line> = lines(s).collect();
    let empty = |i: usize| all.get(i).is_none_or(|l| l.text.trim().is_empty());
    let (mut out, mut from) = (String::new(), 0);
    // The open block of code, and whether it stands in a quote.
    let mut fence: Option<(Fence, bool)> = None;
    let mut column = 0;
    let mut i = 0;
    while i < all.len() {
        let line = &all[i];
        let quote = quoted(line.text, column);
        if let Some((open, in_quote)) = &fence {
            // (With the quote its block ends too.)
            let text = if *in_quote { quote.map(|q| q.words) } else { Some(line.text) };
            if text.is_none_or(|t| closes_fence(t, open)) {
                fence = None;
            }
            if text.is_some() {
                i += 1;
                continue;
            }
        }
        let words = quote.map_or(line.text.trim(), |q| q.words);
        let words = &words[items(words)..];
        if let Some((ch, len)) = opens_fence(words) {
            fence = Some((Fence { ch, len, start: line.start, alone: false }, quote.is_some()));
            i += 1;
            continue;
        }
        let Some(first) = quote else {
            let blanks = line.text.len() - line.text.trim_start().len();
            let marks = items(&line.text[blanks..]);
            if marks > 0 {
                column = blanks + marks;
            } else if blanks == 0 && !words.is_empty() && (i == 0 || empty(i - 1)) {
                column = 0;
            }
            i += 1;
            continue;
        };
        if !first.lead.trim().is_empty() {
            column = first.lead.len();
        }
        // The next lines of the same quote.
        let next = |k: usize| all.get(k).and_then(|l| quoted(l.text, column)).filter(|q| q.deep == first.deep && q.lead.trim().is_empty());
        let rule = next(i + 1).filter(|r| r.words.contains('|') && is_delimiter_row(r.words) && cells(r.words) == cells(words));
        if rule.is_none() || !words.contains('|') || words.starts_with('#') {
            i += 1;
            continue;
        }
        out.push_str(&s[from..line.start]);
        if i > 0 && !empty(i - 1) && first.lead.trim().is_empty() {
            // Else it would go on with the words of the quote.
            out.push('\n');
        }
        for text in [first.lead, words, "\n"] {
            out.push_str(text);
        }
        i += 1;
        while let Some(row) = next(i).filter(|r| !r.words.is_empty() && !r.words.starts_with('#') && items(r.words) == 0 && !is_rule_line(r.words) && opens_fence(r.words).is_none()) {
            for text in [row.lead, row.words, "\n"] {
                out.push_str(text);
            }
            i += 1;
        }
        // (A quote with nothing in it would be drawn as an empty frame.)
        while next(i).is_some_and(|r| r.words.is_empty()) {
            i += 1;
        }
        if !empty(i) {
            out.push('\n');
        }
        from = all.get(i).map_or(s.len(), |l| l.start);
    }
    if from == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[from..]);
    Cow::Owned(out)
}

/// The text with its bare addresses as links.
fn with_links(text: &str) -> Cow<'_, str> {
    if !text.contains("://") {
        return Cow::Borrowed(text);
    }
    let found = addresses(text);
    if found.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 2 * found.len());
    let mut from = 0;
    for (start, end) in found {
        out.push_str(&text[from..start]);
        out.push('<');
        out.push_str(&text[start..end]);
        out.push('>');
        from = end;
    }
    out.push_str(&text[from..]);
    Cow::Owned(out)
}

/// Where the bare addresses stand.
fn addresses(s: &str) -> Vec<(usize, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    // The open block of code, and whether it stands in a quote.
    let mut fence: Option<(Fence, bool)> = None;
    // Up to here it is code that began on an earlier line.
    let mut skip = 0;
    // Where the text of each open list item begins. Behind a blank line four
    // spaces more than that (or than the page) are code.
    let mut columns: Vec<usize> = Vec::new();
    let (mut blank, mut code) = (true, false);
    // HTML goes on to the next blank line, and is shown as it is.
    let mut html = false;
    for line in lines(s) {
        // (In a quote it is all the same, behind its marks.)
        let quoted = match &fence {
            Some((_, false)) => 0,
            _ => quote_len(line.text),
        };
        let (start, text) = (line.start + quoted, &line.text[quoted..]);
        if let Some((open, in_quote)) = &fence {
            // (With the quote its block ends too.)
            let left = *in_quote && quoted == 0;
            if left || closes_fence(text, open) {
                fence = None;
                blank = true;
            }
            if !left {
                continue;
            }
        }
        let t = text.trim_start();
        if t.is_empty() {
            (blank, html) = (true, false);
            continue;
        }
        let indent = text.len() - t.len();
        let wide: usize = text[..indent].chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
        let after_blank = std::mem::take(&mut blank);
        let mut rest = t;
        let is_item = |t: &str| list_marker(t).filter(|_| !is_rule_line(t));
        if after_blank || is_item(t).is_some() {
            while columns.last().is_some_and(|c| *c > wide) {
                columns.pop();
            }
        }
        code = wide >= columns.last().map_or(0, |c| *c) + 4 && (after_blank || code);
        if code {
            continue;
        }
        // "1. ```bash": the block may begin beside the item's number.
        let mut column = wide;
        while let Some(n) = is_item(rest) {
            column += n.min(5);
            columns.push(column);
            rest = &rest[n..];
        }
        if let Some((ch, len)) = opens_fence(rest) {
            fence = Some((Fence { ch, len, start: line.start, alone: false }, quoted > 0));
            continue;
        }
        if html {
            continue;
        }
        if is_rule_line(t) || t.starts_with('#') {
            blank = true;
        }
        if html_block(t) {
            html = true;
            continue;
        }
        // `[name]: address` says where a link leads and is not shown. (A
        // footnote, `[^1]: …`, is, and so is "[Nguồn]: xem https://…".)
        // One cannot begin inside a paragraph.
        if after_blank && t.starts_with('[') && !t.starts_with("[^") {
            let to = t.find("]:").filter(|i| !t[1..*i].contains(']')).map(|i| t[i + 2..].trim());
            let title = |t: &str| t.is_empty() || t.starts_with(['"', '\'', '(']);
            if to.is_some_and(|to| title(to.split_once(char::is_whitespace).map_or("", |(_, t)| t.trim()))) {
                blank = true;
                continue;
            }
        }
        let end = line.start + line.text.len();
        let mut p = (start + indent).max(skip);
        while p < end {
            match b[p] {
                b'\\' => p += 2,
                b'`' => {
                    let n = run_len(b, p, end);
                    // Of a heading it is one line, of a table one cell.
                    let row = t.starts_with('|');
                    let cell = if row { (p + n..end).find(|&i| b[i] == b'|' && b[i - 1] != b'\\').unwrap_or(end) } else { end };
                    p = code_end(s, p + n, n, cell, row || t.starts_with('#')).unwrap_or(p + n);
                    skip = p;
                }
                b'[' => p = link_end(b, p, end).unwrap_or(p + 1),
                b'<' => {
                    let tag = b.get(p + 1).is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'/' | b'!'));
                    let close = if tag { b[p..end].iter().position(|&c| c == b'>').map(|i| p + i) } else { None };
                    p = autolink_end(b, p, end).or(close).map_or(p + 1, |q| q + 1);
                }
                b'h' if !s[..p].chars().next_back().is_some_and(char::is_alphanumeric) => match address(s, p, end) {
                    Some(e) => {
                        out.push((p, e));
                        p = e;
                    }
                    None => p += 1,
                },
                _ => p += 1,
            }
        }
    }
    out
}

/// How much of a line its quote marks take (`> `, `> > `).
fn quote_len(line: &str) -> usize {
    let mut n = 0;
    loop {
        let rest = &line[n..];
        let t = rest.trim_start_matches(' ');
        if rest.len() - t.len() > 3 || !t.starts_with('>') {
            return n;
        }
        n += rest.len() - t.len() + 1;
        n += line[n..].starts_with(' ') as usize;
    }
}

/// Whether HTML begins here that goes on to the next blank line: a tag that makes
/// a block. ("<b>Nguồn:</b> https://…" is a paragraph.)
fn html_block(t: &str) -> bool {
    const BLOCKS: &[&str] = &["address", "article", "aside", "blockquote", "body", "center", "details", "dd", "div", "dl", "dt", "figcaption", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "head", "header", "hr", "html", "iframe", "li", "link", "main", "menu", "nav", "ol", "p", "pre", "script", "section", "style", "summary", "table", "tbody", "td", "textarea", "tfoot", "th", "thead", "title", "tr", "ul"];
    let Some(t) = t.strip_prefix('<') else { return false };
    let t = t.strip_prefix('/').unwrap_or(t);
    let name = &t[..t.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(t.len())];
    let ends = t[name.len()..].chars().next().is_none_or(|c| c == '>' || c == '/' || c.is_whitespace());
    ends && BLOCKS.iter().any(|b| name.eq_ignore_ascii_case(b))
}

/// The end of the address that begins at `p`.
fn address(s: &str, p: usize, end: usize) -> Option<usize> {
    let scheme = ["https://", "http://"].iter().find(|k| s[p..end].starts_with(**k))?;
    // Punctuation of other scripts ends it as a space does.
    let end = s[p..end].find(['。', '，', '、', '；', '：', '！', '？', '（', '【', '《', '「', '『', '“', '‘', '）', '】', '》', '」', '』', '”', '’', '…', '»', '—', '–']).map_or(end, |i| p + i);
    let mut e = bare_url_end(s, p, end)?;
    // `…/Foo_(bar)`: a bracket that was opened in it belongs to it.
    let open = |t: &str| t.matches('(').count() > t.matches(')').count();
    while e < end && s.as_bytes()[e] == b')' && open(&s[p..e]) {
        e += 1;
    }
    // (In `<…>` nothing can be escaped: with a backslash it stays as it is.)
    (s[p + scheme.len()..e].starts_with(char::is_alphanumeric) && !s[p..e].contains('\\')).then_some(e)
}

/// The end of the code that `n` backticks before `p` have begun: a run as long,
/// up to `end` on its own line or (unless it stands `alone`) on those that go on
/// with the same paragraph.
fn code_end(s: &str, p: usize, n: usize, end: usize, alone: bool) -> Option<usize> {
    let run_in = |mut p: usize, end: usize| {
        while p < end {
            p += s[p..end].find('`')?;
            let run = run_len(s.as_bytes(), p, end);
            p += run;
            if run == n {
                return Some(p);
            }
        }
        None
    };
    if let Some(q) = run_in(p, end) {
        return Some(q);
    }
    if alone {
        return None;
    }
    for line in lines(&s[end..]).skip(1) {
        let t = line.text[quote_len(line.text)..].trim_start();
        if t.is_empty() || t.starts_with(['#', '|']) || list_marker(t).is_some() || is_rule_line(t) || opens_fence(t).is_some() {
            return None;
        }
        if let Some(q) = run_in(end + line.start, end + line.start + line.text.len()) {
            return Some(q);
        }
    }
    None
}

/// The end of `[name](address)` or `[name][ref]` that begins at `p`.
fn link_end(b: &[u8], p: usize, end: usize) -> Option<usize> {
    let mut depth = 0;
    let mut q = p;
    while q < end {
        match b[q] {
            b'\\' => q += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return match b.get(q + 1).filter(|_| q + 1 < end) {
                        Some(b'(') => dest_end(b, q + 2, end).map(|e| e + 1),
                        Some(b'[') => b[q + 2..end].iter().position(|&c| c == b']').map(|i| q + 3 + i),
                        _ => None,
                    };
                }
            }
            _ => {}
        }
        q += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{drawable, with_links};
    use eframe::egui;
    use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

    /// The words the viewer paints for `md`, drawn as an answer is.
    fn painted(md: &str) -> String {
        fn words(shape: &egui::Shape, out: &mut String) {
            match shape {
                egui::Shape::Vec(all) => all.iter().for_each(|s| words(s, out)),
                egui::Shape::Text(t) => {
                    out.push_str(t.galley.text());
                    out.push('\n');
                }
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        let mut cache = CommonMarkCache::default();
        let mut out = String::new();
        // (A table is laid out unseen in its first frame.)
        for _ in 0..4 {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 2000.0));
            let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let mut drawn = ctx.run_ui(input, |ui| {
                CommonMarkViewer::new().show(ui, &mut cache, &drawable(md));
            });
            drawn.textures_delta.clear();
            out.clear();
            drawn.shapes.iter().for_each(|s| words(&s.shape, &mut out));
        }
        out
    }

    #[test]
    fn what_follows_a_table_in_a_quote_is_drawn() {
        for md in [
            "MODAU\n\n> | Hang | Gia |\n> |---|---|\n> | Ao | 150.000 |\n\nPHANSAU1\n\nPHANSAU2\n",
            "MODAU\n\n> Bao gia:\n>\n> - Loai\n>\n>   | Hang | Gia |\n>   |---|---|\n>   | Ao | 150.000 |\n> - PHANSAU1\n\nPHANSAU2",
            "MODAU\n\n1. Muc\n\n   > | Hang | Gia |\n   > |---|---|\n   > | Ao | 150.000 |\n\n   PHANSAU1\n2. PHANSAU2",
        ] {
            let seen = painted(md);
            for part in ["MODAU", "Hang", "150.000", "PHANSAU1", "PHANSAU2"] {
                assert!(seen.contains(part), "{part} of {md:?}: {seen}");
            }
        }
    }

    #[test]
    fn tables_come_out_of_quotes() {
        for (text, want) in [
            ("> | a | b |\n> |---|---|\n> | 1 | 2 |", "| a | b |\n|---|---|\n| 1 | 2 |\n"),
            // The quote goes on in front of it and behind it.
            ("> Giá:\n> | a | b |\n> |---|:-:|\n> | 1 | 2 |\n>\n> Hết.\n\nSau", "> Giá:\n\n| a | b |\n|---|:-:|\n| 1 | 2 |\n\n> Hết.\n\nSau"),
            ("> a | b\n> ---|---\n> 1 | 2\nSau", "a | b\n---|---\n1 | 2\n\nSau"),
            (">> | a |\n>> |---|\n>> | 1 |\n> x", "| a |\n|---|\n| 1 |\n\n> x"),
            ("> [!NOTE]\n> | a |\n> |---|\n> | https://a.vn |\n", "> [!NOTE]\n\n| a |\n|---|\n| <https://a.vn> |\n"),
            // In a list it stays in its item.
            ("- mục\n  > | a |\n  > |---|\n  > | 1 |\n\n  tiếp", "- mục\n\n  | a |\n  |---|\n  | 1 |\n\n  tiếp"),
            ("- > | a |\n  > |---|\n  > | 1 |\n- hai", "- | a |\n  |---|\n  | 1 |\n\n- hai"),
            ("> - m\n>   | a |\n>   |---|\n>   | 1 |\n> - n", "> - m\n\n| a |\n|---|\n| 1 |\n\n> - n"),
            ("```\n> x\n```\n> | a |\n> |---|\n", "```\n> x\n```\n\n| a |\n|---|\n"),
        ] {
            assert_eq!(drawable(text), want, "{text:?}");
        }
    }

    #[test]
    fn everything_else_stays_as_it_is() {
        for text in [
            "| a | b |\n|---|---|\n| 1 | 2 |\n\n> trích dẫn\n\nSau",
            "> Chọn a | b\n> rồi xong",
            "> tiêu đề\n> ---\n> a | b",
            "> | a | b |\n> |---|\n",
            "```md\n> | a | b |\n> |---|---|\n> | 1 | 2 |\n```",
            "> ```\n> | a | b |\n> |---|---|\n> ```\n\nSau",
            "Mã:\n\n    > | a |\n    > |---|",
            "if a > b || c > d { }",
            "> đang viết | a",
        ] {
            assert_eq!(drawable(text), text);
        }
    }

    #[test]
    fn bare_addresses_become_links() {
        for (text, want) in [
            ("Xem https://gilotex.pro.vn/ nhé", "Xem <https://gilotex.pro.vn/> nhé"),
            ("(https://a.vn/x_y?q=1&b=2).", "(<https://a.vn/x_y?q=1&b=2>)."),
            ("**http://localhost:3000**", "**<http://localhost:3000>**"),
            ("- https://a.vn\n- https://b.vn", "- <https://a.vn>\n- <https://b.vn>"),
            ("- mục\n    https://a.vn", "- mục\n    <https://a.vn>"),
            ("| Tên | https://a.vn/b |", "| Tên | <https://a.vn/b> |"),
            ("https://vi.wikipedia.org/wiki/Rust_(ngôn_ngữ)", "<https://vi.wikipedia.org/wiki/Rust_(ngôn_ngữ)>"),
            ("见 https://a.cn/b。好", "见 <https://a.cn/b>。好"),
            ("[ghi chú] https://a.vn", "[ghi chú] <https://a.vn>"),
            ("Theo nguồn[^1].\n\n[^1]: https://a.vn/b", "Theo nguồn[^1].\n\n[^1]: <https://a.vn/b>"),
            ("See https://example.com/docs—it explains", "See <https://example.com/docs>—it explains"),
            ("1. Mở:\n\n   https://a.vn", "1. Mở:\n\n   <https://a.vn>"),
            ("<https://b.vn> và https://a.vn", "<https://b.vn> và <https://a.vn>"),
            ("1. ```bash\n   curl https://a.vn/x.sh\n\n   curl https://b.vn/y.sh\n   ```\n\nXem https://c.vn", "1. ```bash\n   curl https://a.vn/x.sh\n\n   curl https://b.vn/y.sh\n   ```\n\nXem <https://c.vn>"),
            ("<b>Nguồn:</b> https://a.vn/b", "<b>Nguồn:</b> <https://a.vn/b>"),
            ("<tên-miền> là của bạn\nXem https://a.vn", "<tên-miền> là của bạn\nXem <https://a.vn>"),
            ("[Nguồn]: xem thêm https://a.vn", "[Nguồn]: xem thêm <https://a.vn>"),
            ("- a\n  - b\n\n    https://a.vn\n\n  https://b.vn", "- a\n  - b\n\n    <https://a.vn>\n\n  <https://b.vn>"),
            ("> Xem https://a.vn", "> Xem <https://a.vn>"),
            ("## B\nhttps://a.vn", "## B\n<https://a.vn>"),
            ("1. Mở terminal (Ctrl+`)\n2. Mở https://a.vn/docs\n3. Chạy `npm start`", "1. Mở terminal (Ctrl+`)\n2. Mở <https://a.vn/docs>\n3. Chạy `npm start`"),
            ("**Nguồn:**\n[1]: https://a.vn/x", "**Nguồn:**\n[1]: <https://a.vn/x>"),
            ("访问 https://a.cn（官网）。", "访问 <https://a.cn>（官网）。"),
        ] {
            assert_eq!(with_links(text), want);
        }
    }

    #[test]
    fn what_is_a_link_or_code_already_stays() {
        for text in [
            "không có gì",
            "[tên](https://a.vn/b)",
            "[https://a.vn](https://a.vn)",
            "![ảnh](https://a.vn/b.png)",
            "[tên][1]\n\n[1]: https://a.vn/b",
            "<https://a.vn>",
            "<a href=\"https://a.vn\">a</a>",
            "`curl https://a.vn`",
            "`` a ` https://a.vn ``",
            "`hai dòng\nhttps://a.vn`",
            "```\nhttps://a.vn\n```",
            "Đoạn.\n\n    curl https://a.vn",
            "xhttps://a.vn",
            "https://",
            "https://…",
            "ftp://a.vn",
            "**Cài đặt:**\n\n    curl https://a.vn/install.sh | sh\n    curl https://b.vn",
            "1. Chạy:\n\n       curl https://a.vn/x.sh",
            "---\n\n    curl https://a.vn",
            "https://github.com/user/my\\_repo",
            "1. bước\n\n  Thêm\n\n    curl https://a.vn/x",
            "> Chạy:\n>\n>     curl https://a.vn",
            "> ```\n> https://a.vn\n> ```",
            "```\n> ```\nhttps://a.vn\n```",
            "## B\n    curl https://a.vn",
            "1. Mở terminal (Ctrl + `)\n2. Chạy `curl -fsSL https://a.vn/install.sh | sh`",
            "| Ctrl+` | Mở |\n| `curl https://a.vn` | Tải |",
            "## Terminal (Ctrl+`)\nChạy `curl https://a.vn`",
            "[1]: https://a.vn/x\n[2]: https://b.vn/y",
            "| https://a.vn/?f=A\\|B |",
            "https://a.vn\\",
            "<details>\n<summary>Nguồn</summary>\nhttps://a.vn/b\n</details>",
        ] {
            assert_eq!(with_links(text), text);
        }
        assert_eq!(with_links("```\nhttps://a.vn\n```\nhttps://b.vn"), "```\nhttps://a.vn\n```\n<https://b.vn>");
    }
}
