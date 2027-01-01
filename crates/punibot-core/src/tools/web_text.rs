//! What a web address answers, as text to read in parts: bytes in whatever
//! encoding, JSON with line breaks, feeds as a list; then a range of lines, the
//! headings further on, or only the passages about something.

use quick_xml::events::Event;
use std::collections::HashSet;

use super::web_html::{decode_entities, strip_tags};
use super::words::{fold, words};

// -------------------------------------------------------------- encoding

/// The Windows code page of an encoding as pages name it.
fn code_page(label: &str) -> Option<u32> {
    let l = label.trim().trim_matches(['"', '\'']).to_ascii_lowercase().replace('_', "-");
    if let Some(n) = l.strip_prefix("windows-").or_else(|| l.strip_prefix("cp")).or_else(|| l.strip_prefix("x-cp")).and_then(|n| n.parse::<u32>().ok()) {
        return matches!(n, 866 | 874 | 932 | 936 | 949 | 950 | 1250..=1258).then_some(n);
    }
    if let Some(n) = l.strip_prefix("iso-8859-").and_then(|n| n.trim_end_matches(['e', 'i', '-']).parse::<u32>().ok()) {
        // Browsers read Latin 1 and Latin 5 as the Windows sets, which have more in them.
        return match n {
            1 => Some(1252),
            9 => Some(1254),
            11 => Some(874),
            2..=8 | 13 | 15 => Some(28590 + n),
            _ => None,
        };
    }
    Some(match l.as_str() {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" => 65001,
        "latin1" | "latin-1" | "l1" | "us-ascii" | "ascii" => 1252,
        "utf-16" | "utf-16le" => 1200,
        "utf-16be" => 1201,
        "gb2312" | "gbk" | "x-gbk" | "gb-2312-80" | "chinese" | "csgb2312" => 936,
        "gb18030" => 54936,
        "big5" | "big5-hkscs" | "cn-big5" | "x-x-big5" => 950,
        "shift-jis" | "sjis" | "x-sjis" | "ms-kanji" => 932,
        "euc-jp" | "x-euc-jp" => 20932,
        "iso-2022-jp" => 50220,
        "euc-kr" | "ks-c-5601-1987" | "ksc5601" | "korean" => 949,
        "koi8-r" | "koi8" => 20866,
        "koi8-u" => 21866,
        "ibm866" => 866,
        "tis-620" => 874,
        "macintosh" | "x-mac-roman" => 10000,
        _ => return None,
    })
}

fn value_after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = text[text.find(key)? + key.len()..].trim_start().strip_prefix('=')?.trim_start().trim_start_matches(['"', '\'']);
    let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | ':' | '.')).unwrap_or(rest.len());
    Some(&rest[..end]).filter(|v| !v.is_empty())
}

/// The encoding a page or an XML file names at its beginning.
fn named_inside(bytes: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    if head.trim_start().starts_with("<?xml") {
        let line = head.split("?>").next().unwrap_or("");
        return value_after(line, "encoding").map(str::to_string);
    }
    let mut rest = head.as_str();
    while let Some(i) = rest.find("<meta") {
        let tag = rest[i..].split('>').next().unwrap_or("");
        if let Some(v) = value_after(tag, "charset") {
            // A page that can be read this far is not UTF-16, whatever it says.
            return Some(if v.starts_with("utf-16") { "utf-8".into() } else { v.to_string() });
        }
        rest = &rest[i + 5..];
    }
    None
}

#[cfg(windows)]
fn from_page(bytes: &[u8], page: u32) -> Option<String> {
    use windows_sys::Win32::Globalization::{FoldStringW, MultiByteToWideChar, MAP_PRECOMPOSED};
    let len = i32::try_from(bytes.len()).ok().filter(|l| *l > 0)?;
    unsafe {
        let n = MultiByteToWideChar(page, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
        if n <= 0 {
            return None;
        }
        let mut wide = vec![0u16; n as usize];
        let n = MultiByteToWideChar(page, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n);
        wide.truncate(n.max(0) as usize);
        // The Vietnamese page writes tone marks as characters of their own.
        if page == 1258 && !wide.is_empty() {
            let mut whole = vec![0u16; wide.len()];
            let m = FoldStringW(MAP_PRECOMPOSED, wide.as_ptr(), wide.len() as i32, whole.as_mut_ptr(), whole.len() as i32);
            if m > 0 {
                whole.truncate(m as usize);
                wide = whole;
            }
        }
        (!wide.is_empty()).then(|| String::from_utf16_lossy(&wide))
    }
}

#[cfg(not(windows))]
fn from_page(bytes: &[u8], page: u32) -> Option<String> {
    (page == 1252).then(|| bytes.iter().map(|b| *b as char).collect())
}

/// Bytes as text. The encoding the server names comes first, then the one named
/// in the page, then UTF-8, then Windows-1252.
pub fn decode(bytes: &[u8], content_type: &str) -> String {
    let wide = |b: &[u8], little: bool| {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| if little { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        return wide(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFE\xFF") {
        return wide(rest, false);
    }
    let named = value_after(&content_type.to_ascii_lowercase(), "charset").map(str::to_string).or_else(|| named_inside(bytes)).and_then(|l| code_page(&l));
    let page = named.unwrap_or_else(|| match std::str::from_utf8(bytes) {
        Ok(_) => 65001,
        // Only the last character is cut off.
        Err(e) if e.error_len().is_none() => 65001,
        Err(_) => 1252,
    });
    match page {
        65001 => String::from_utf8_lossy(bytes).into_owned(),
        1200 | 1201 => wide(bytes, page == 1200),
        _ => from_page(bytes, page).unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned()),
    }
}

// ------------------------------------------------------------------ JSON

/// Copies the string `s` begins with; `\u1ea5` becomes the letter it stands for.
fn json_string(s: &str, out: &mut String) -> usize {
    let b = s.as_bytes();
    out.push('"');
    let (mut from, mut i) = (1, 1);
    while i < b.len() && b[i] != b'"' {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        let unit = |at: usize| s.get(at..at + 6).and_then(|e| e.strip_prefix("\\u")).and_then(|h| u32::from_str_radix(h, 16).ok());
        let Some(hi) = unit(i) else {
            i += 2;
            continue;
        };
        let (code, len) = match (hi, unit(i + 6)) {
            (0xd800..=0xdbff, Some(lo @ 0xdc00..=0xdfff)) => (0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00), 12),
            _ => (hi, 6),
        };
        if let Some(c) = char::from_u32(code).filter(|c| !c.is_control() && !matches!(c, '"' | '\\')) {
            out.push_str(&s[from..i]);
            out.push(c);
            from = i + len;
        }
        i += len;
    }
    let end = (i + 1).min(b.len());
    out.push_str(&s[from.min(end)..end]);
    end
}

/// JSON with line breaks, in its own order and with its numbers as they are.
/// What fits into one line stays in one. `None`: it is no JSON, or one that
/// would only be blanks (every bracket inside brackets stands further in).
pub fn pretty_json(raw: &str) -> Option<String> {
    const LINE: usize = 100;
    const MOST: (usize, usize) = (60, 64 << 20);
    let raw = raw.trim();
    serde_json::from_str::<serde::de::IgnoredAny>(raw).ok()?;
    let b = raw.as_bytes();
    // Where the bracket at `at` closes, when that is near.
    let near = |at: usize| -> Option<usize> {
        let (mut depth, mut text, mut size) = (0, false, 0);
        let mut i = at;
        while i < b.len() && size <= LINE && i - at < 4 * LINE {
            match b[i] {
                b'\\' if text => i += 1,
                b'"' => text = !text,
                b'[' | b'{' if !text => depth += 1,
                b']' | b'}' if !text => depth -= 1,
                _ => {}
            }
            size += (text || !b.get(i).is_some_and(u8::is_ascii_whitespace)) as usize;
            i += 1;
            if depth == 0 {
                return Some(i);
            }
        }
        None
    };
    let mut out = String::with_capacity(raw.len() + raw.len() / 4);
    let mut depth = 0usize;
    // Up to here everything goes into one line.
    let mut flat = 0;
    let mut i = 0;
    let step = |out: &mut String, depth: usize| {
        out.push('\n');
        (0..depth).for_each(|_| out.push_str("  "));
    };
    while i < b.len() {
        if depth > MOST.0 || out.len() > MOST.1 {
            return None;
        }
        match b[i] {
            b'"' => {
                i += json_string(&raw[i..], &mut out);
                continue;
            }
            c @ (b'{' | b'[') => {
                out.push(c as char);
                if i >= flat {
                    match near(i) {
                        Some(end) => flat = end,
                        None => {
                            depth += 1;
                            step(&mut out, depth);
                        }
                    }
                }
            }
            c @ (b'}' | b']') => {
                if i >= flat {
                    depth = depth.saturating_sub(1);
                    step(&mut out, depth);
                }
                out.push(c as char);
            }
            b',' => {
                out.push(',');
                if i < flat {
                    out.push(' ');
                } else {
                    step(&mut out, depth);
                }
            }
            b':' => out.push_str(": "),
            c if c.is_ascii_whitespace() => {}
            c => out.push(c as char),
        }
        i += 1;
    }
    Some(out)
}

// ----------------------------------------------------------------- feeds

fn short(text: &str, max: usize) -> String {
    let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match t.char_indices().nth(max) {
        None => t,
        Some((i, _)) => {
            let cut = t[..i].rfind(' ').filter(|s| *s > i / 2).unwrap_or(i);
            format!("{}…", t[..cut].trim_end_matches([',', ';', ' ']))
        }
    }
}

/// An RSS or Atom feed as its title and a list. `None`: it is no feed.
pub fn feed(xml: &str) -> Option<(String, String)> {
    let head: String = xml.chars().take(2_000).collect::<String>().to_lowercase();
    if !["<rss", "<feed", "<rdf:rdf"].iter().any(|t| head.contains(t)) {
        return None;
    }
    #[derive(Default)]
    struct Item {
        title: String,
        link: String,
        date: String,
        text: String,
    }
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().check_end_names = false;
    let mut title = String::new();
    let mut items: Vec<Item> = Vec::new();
    let mut now: Option<Item> = None;
    let mut field = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                match name.as_str() {
                    "item" | "entry" => now = Some(Item::default()),
                    "link" => {
                        let get = |k: &str| e.attributes().with_checks(false).flatten().find(|a| a.key.as_ref() == k.as_bytes()).map(|a| decode_entities(&String::from_utf8_lossy(&a.value)));
                        if let (Some(it), Some(href)) = (now.as_mut(), get("href")) {
                            if it.link.is_empty() || get("rel").is_none_or(|r| r == "alternate") {
                                it.link = href;
                            }
                        }
                    }
                    _ => {}
                }
                field.clear();
            }
            Ok(Event::Text(t)) => field.push_str(&decode_entities(&String::from_utf8_lossy(&t))),
            Ok(Event::CData(t)) => field.push_str(&String::from_utf8_lossy(&t)),
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_lowercase();
                let value = std::mem::take(&mut field);
                match (name.as_str(), now.as_mut()) {
                    ("item" | "entry", _) => items.extend(now.take()),
                    ("title", Some(it)) if it.title.is_empty() => it.title = short(&strip_tags(&value), 300),
                    ("title", None) if title.is_empty() => title = short(&strip_tags(&value), 300),
                    ("link" | "guid", Some(it)) if it.link.is_empty() && value.trim().starts_with("http") => it.link = value.trim().to_string(),
                    ("pubdate" | "published" | "date", Some(it)) => it.date = value.trim().to_string(),
                    ("updated", Some(it)) if it.date.is_empty() => it.date = value.trim().to_string(),
                    ("description" | "summary" | "content" | "encoded", Some(it)) if it.text.is_empty() => it.text = short(&strip_tags(&value), 300),
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    if items.is_empty() && title.is_empty() {
        return None;
    }
    let list: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let name = if it.title.is_empty() { &it.link } else { &it.title };
            let mut s = if it.link.is_empty() { format!("{}. {name}", i + 1) } else { format!("{}. [{name}]({})", i + 1, it.link) };
            if !it.date.is_empty() {
                s.push_str(&format!(" ({})", it.date));
            }
            if !it.text.is_empty() && it.text != it.title {
                s.push_str(&format!("\n   {}", it.text));
            }
            s
        })
        .collect();
    Some((title, if list.is_empty() { "(The feed has no entries.)".into() } else { list.join("\n") }))
}

// ------------------------------------------------------- reading in parts

/// The fence of the code block that line `at` (from 0) stands in.
fn fence_before<'a>(lines: &[&'a str], at: usize) -> Option<&'a str> {
    let mut open: Option<&str> = None;
    for l in &lines[..at.min(lines.len())] {
        let t = l.trim_start();
        let ticks = t.len() - t.trim_start_matches('`').len();
        match open {
            None if ticks >= 3 && !t[ticks..].contains('`') => open = Some(t),
            Some(o) if ticks >= o.len() - o.trim_start_matches('`').len() && t[ticks..].trim().is_empty() => open = None,
            _ => {}
        }
    }
    open
}

fn cut_line(line: &str, room: usize) -> String {
    if line.len() <= room {
        return line.to_string();
    }
    let end = (0..=room).rev().find(|i| line.is_char_boundary(*i)).unwrap_or(0);
    format!("{}… [{} more characters in this line]", &line[..end], line[end..].chars().count())
}

/// Lines from number `from` (1 is the first) on that fit into `room` bytes: the
/// text and the number of the last one. Code blocks cut in two stay code.
pub fn window(lines: &[&str], from: usize, limit: usize, room: usize) -> (String, usize) {
    let first = from.max(1) - 1;
    let mut out = String::new();
    if let Some(f) = fence_before(lines, first) {
        out.push_str(f);
        out.push('\n');
    }
    let begin = out.len();
    let mut last = first;
    for l in lines.iter().skip(first).take(limit) {
        if out.len() > begin && out.len() + l.len() + 1 > room {
            break;
        }
        out.push_str(&cut_line(l, room));
        out.push('\n');
        last += 1;
    }
    if last < lines.len() {
        if let Some(f) = fence_before(lines, last) {
            if last > first + 1 && lines[last - 1].trim_start() == f {
                // Not the opening line alone.
                last -= 1;
                out.truncate(out.len() - lines[last].len() - 1);
            } else {
                out.push_str(&f[..f.len() - f.trim_start_matches('`').len()]);
            }
        }
    }
    (out.trim_end_matches('\n').to_string(), last)
}

/// A heading with only the words of its links: `[Setup](#setup) guide` is `Setup
/// guide`. In one pass: a page may be one heading with a million links.
fn without_links(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    // Where the brackets stood that begin a link, and how far `out` was looked
    // through for the next one.
    let (mut gone, mut seen) = (Vec::new(), 0);
    loop {
        // (After a link in brackets the next `](` may already lie across both.)
        if !(out.ends_with(']') && rest.starts_with('(')) {
            let Some(m) = rest.find("](") else { break };
            out.push_str(&rest[..=m]);
            rest = &rest[m + 1..];
        }
        let (Some(a), Some(z)) = (out[seen..].find('['), rest.find(')')) else { break };
        gone.push(seen + a);
        seen += a + 1;
        out.pop();
        rest = &rest[z + 1..];
    }
    out.push_str(rest);
    let mut gone = gone.into_iter().peekable();
    out.char_indices().filter(|(i, _)| gone.next_if_eq(i).is_none()).map(|(_, c)| c).collect()
}

/// `(line number, level, heading)` of all headings outside of code.
fn headings(lines: &[&str]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut open: Option<usize> = None;
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim_start();
        let ticks = t.len() - t.trim_start_matches('`').len();
        match open {
            None if ticks >= 3 => open = Some(ticks),
            Some(n) if ticks >= n && t[ticks..].trim().is_empty() => open = None,
            None => {
                let level = l.len() - l.trim_start_matches('#').len();
                if (1..=6).contains(&level) && l[level..].starts_with(' ') {
                    out.push((i + 1, level, short(&without_links(l[level..].trim()), 80)));
                }
            }
            _ => {}
        }
    }
    out
}

/// The headings behind line `after`, with their line numbers: where to go on.
pub fn outline(lines: &[&str], after: usize) -> String {
    const MOST: usize = 25;
    let mut all: Vec<(usize, usize, String)> = headings(lines).into_iter().filter(|h| h.0 > after).collect();
    while all.len() > MOST {
        let deepest = all.iter().map(|h| h.1).max().unwrap_or(1);
        if all.iter().all(|h| h.1 == deepest) {
            all.truncate(MOST);
        } else {
            all.retain(|h| h.1 < deepest);
        }
    }
    all.iter().map(|(n, _, t)| format!("{n} {t}")).collect::<Vec<_>>().join(" · ")
}

/// A piece of the text that is shown as one: a paragraph, an item, a table row, a code block.
struct Piece {
    /// Lines from 0, the last one not included.
    from: usize,
    to: usize,
    /// The first line of the table a row belongs to.
    table: Option<usize>,
    code: bool,
    heading: bool,
    /// Place in the list of headings.
    under: usize,
}

fn pieces(lines: &[&str]) -> (Vec<Piece>, Vec<String>) {
    let heads = headings(lines);
    let mut paths = vec![String::new()];
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut next_head = heads.iter().peekable();
    let mut out: Vec<Piece> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if let Some((_, level, text)) = next_head.next_if(|h| h.0 == i + 1) {
            stack.retain(|s| s.0 < *level);
            stack.push((*level, text.clone()));
            paths.push(stack.iter().map(|s| s.1.as_str()).collect::<Vec<_>>().join(" > "));
            out.push(Piece { from: i, to: i + 1, table: None, code: false, heading: true, under: paths.len() - 1 });
            i += 1;
            continue;
        }
        let l = lines[i].trim_start();
        let under = paths.len() - 1;
        let from = i;
        i += 1;
        if l.is_empty() {
            continue;
        }
        if l.starts_with("```") {
            while i < lines.len() && fence_before(&lines[from..], i - from).is_some() && i - from < 400 {
                i += 1;
            }
            out.push(Piece { from, to: i, table: None, code: true, heading: false, under });
        } else if l.starts_with('|') {
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                i += 1;
            }
            let body = if lines.get(from + 1).is_some_and(|s| s.trim_start().starts_with("|---")) { from + 2 } else { from };
            out.extend((body..i).map(|r| Piece { from: r, to: r + 1, table: (body > from).then_some(from), code: false, heading: false, under }));
        } else {
            let is_item = |s: &str| {
                let t = s.trim_start();
                t.starts_with("- ") || t.split_once(". ").is_some_and(|(n, _)| n.len() < 4 && n.bytes().all(|b| b.is_ascii_digit()))
            };
            while i < lines.len() && i - from < 15 && !lines[i].trim().is_empty() && !is_item(lines[i]) && !lines[i].starts_with(['#', '|']) && !lines[i].trim_start().starts_with("```") {
                i += 1;
            }
            out.push(Piece { from, to: i, table: None, code: false, heading: false, under });
        }
    }
    (out, paths)
}

/// What `find` found.
pub struct Found {
    pub text: String,
    pub shown: usize,
    pub all: usize,
}

/// A long paragraph or code block around its hits.
fn around(text: &str, code: bool, hit: &dyn Fn(&str) -> bool) -> String {
    const LONG: usize = 1_500;
    if text.len() <= LONG {
        return text.to_string();
    }
    let parts: Vec<&str> = if code { text.split_inclusive('\n').collect() } else { text.split_inclusive(". ").flat_map(|s| s.split_inclusive('\n')).collect() };
    let hits: Vec<usize> = parts.iter().enumerate().filter(|(_, p)| hit(p)).map(|(i, _)| i).collect();
    let Some(&first) = hits.first() else { return cut_line(text, LONG) };
    let mut keep = vec![false; parts.len()];
    let mut size = 0;
    let reach = if code { 6 } else { 2 };
    for h in hits {
        for k in keep.iter_mut().zip(&parts).take(h + reach + 1).skip(h.saturating_sub(reach)).filter(|(k, _)| !**k) {
            size += k.1.len();
            *k.0 = size <= LONG * 2;
        }
    }
    keep[first] = true;
    let mut out = String::new();
    let mut gap = false;
    for (k, p) in keep.iter().zip(&parts) {
        if *k {
            if gap {
                out.push_str(if code { "…\n" } else { "… " });
            }
            out.push_str(&cut_line(p, LONG));
            gap = false;
        } else {
            gap = true;
        }
    }
    if gap {
        out.push('…');
    }
    out
}

/// The passages about `query`, with the headings they stand under, in their
/// order on the page. A phrase that occurs as it is counts most, then passages
/// with the most, and the rarest, of its words.
pub fn passages(lines: &[&str], query: &str, room: usize) -> Option<Found> {
    const LITTLE: &[&str] = &["the", "a", "an", "of", "to", "in", "on", "for", "and", "or", "is", "are", "how", "what", "do", "does", "with", "va", "la", "cua", "cho", "cac", "nhung", "mot", "co", "nhu", "nao"];
    let (all, paths) = pieces(lines);
    let phrase = fold(query).split_whitespace().collect::<Vec<_>>().join(" ");
    let mut terms: Vec<String> = words(query);
    terms.sort();
    terms.dedup();
    if terms.iter().any(|t| !LITTLE.contains(&t.as_str())) {
        terms.retain(|t| !LITTLE.contains(&t.as_str()));
    }
    let text_of = |p: &Piece| lines[p.from..p.to].join("\n");
    let sets: Vec<(HashSet<String>, HashSet<String>, bool)> = all
        .iter()
        .map(|p| {
            let t = text_of(p);
            let whole = phrase.chars().count() >= 2 && fold(&t).split_whitespace().collect::<Vec<_>>().join(" ").contains(&phrase);
            (words(&t).into_iter().collect(), words(&paths[p.under]).into_iter().collect(), whole)
        })
        .collect();
    let has = |set: &HashSet<String>, t: &str| set.contains(t) || t.len() >= 4 && set.iter().any(|w| w.starts_with(t));
    let weights: Vec<f32> = terms.iter().map(|t| (1.0 + all.len() as f32 / (1.0 + sets.iter().filter(|s| has(&s.0, t)).count() as f32)).ln()).collect();
    let total: f32 = weights.iter().sum();
    let mut ranked: Vec<(f32, usize)> = sets
        .iter()
        .enumerate()
        .map(|(i, (own, above, whole))| {
            let mut score = 0.0;
            let mut own_hits = 0;
            for (t, w) in terms.iter().zip(&weights) {
                if has(own, t) {
                    score += w;
                    own_hits += 1;
                } else if has(above, t) {
                    score += w * 0.5;
                }
            }
            (if *whole { score + total + 1.0 } else if own_hits > 0 { score } else { 0.0 }, i)
        })
        .filter(|(s, _)| *s > 0.0)
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let best = ranked.first()?.0;
    // Half as good as the best one is about something else.
    ranked.retain(|(s, _)| *s > best * 0.55);
    let found = ranked.len();
    let hit = |s: &str| {
        let set: HashSet<String> = words(s).into_iter().collect();
        fold(s).contains(&phrase) || terms.iter().any(|t| has(&set, t))
    };
    // Short neighbours in the same section come along: a lead to a code block, the sentence after.
    let mut show = vec![false; all.len()];
    let mut used = 0;
    let mut shown = 0;
    for (_, i) in ranked.iter().take(12) {
        let mut group = vec![*i];
        let near = |n: usize| all.get(n).filter(|p| p.under == all[*i].under && !p.heading).map(|p| lines[p.from..p.to].iter().map(|l| l.len()).sum::<usize>());
        if all[*i].heading {
            // What the section begins with.
            let mut size = 0;
            for n in i + 1..all.len() {
                let Some(len) = near(n).filter(|_| size < 800) else { break };
                size += len;
                group.push(n);
            }
        } else {
            group.extend([i.wrapping_sub(1), i + 1].into_iter().filter(|n| near(*n).is_some_and(|len| len <= 400)));
        }
        let size: usize = group.iter().filter(|g| !show[**g]).map(|g| text_of(&all[*g]).len().min(3_000) + 60).sum();
        if used + size > room && shown > 0 {
            break;
        }
        used += size;
        shown += 1;
        group.into_iter().for_each(|g| show[g] = true);
    }
    let mut out = String::new();
    let mut last: Option<usize> = None;
    for (i, p) in all.iter().enumerate().filter(|(i, _)| show[*i]) {
        let follows = last.is_some_and(|l| l + 1 == i && all[l].under == p.under);
        if !follows {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            let path = &paths[p.under];
            out.push_str(&if path.is_empty() { format!("[line {}]\n", p.from + 1) } else { format!("[line {}, under: {path}]\n", p.from + 1) });
        } else if p.table.is_some() && last.is_some_and(|l| all[l].table == p.table) {
            out.push('\n');
        } else {
            out.push_str(if last.is_some_and(|l| all[l].to < p.from) { "\n\n" } else { "\n" });
        }
        if let Some(head) = p.table.filter(|t| !follows || last.is_some_and(|l| all[l].table != Some(*t))) {
            out.push_str(&format!("{}\n{}\n", lines[head], lines[head + 1]));
        }
        out.push_str(around(&text_of(p), p.code, &hit).trim_end());
        last = Some(i);
    }
    Some(Found { text: out, shown, all: found })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_of_old_pages() {
        let ct = "text/html; charset=";
        assert_eq!(decode("Tiếng Việt".as_bytes(), "text/html"), "Tiếng Việt");
        assert_eq!(decode(b"caf\xe9 \x93x\x94", "text/html"), "café “x”");
        assert_eq!(decode(b"caf\xe9", &format!("{ct}ISO-8859-1")), "café");
        assert_eq!(decode(b"\xcf\xf0\xe8\xe2\xe5\xf2", &format!("{ct}\"windows-1251\"; x=1")), "Привет");
        // Tone marks of their own become one letter with the vowel.
        assert_eq!(decode(b"Vi\xea\xf2t Nam \xf0\xe2\xect n\xfd\xf5\xecc", &format!("{ct}windows-1258")), "Việt Nam đất nước");
        assert_eq!(decode(b"\xc4\xe3\xba\xc3", &format!("{ct}gb2312")), "你好");
        assert_eq!(decode(b"\x82\xb1\x82\xf1", "text/html;charset=Shift_JIS"), "こん");
        // Named in the page, the server's word first, marks before both.
        assert_eq!(decode(b"<html><head><meta name=a content='b'><meta http-equiv=Content-Type content=\"text/html; charset=windows-1251\">\xcf", "text/html").chars().last(), Some('П'));
        assert_eq!(decode(b"<meta charset=windows-1251>\xe9", &format!("{ct}latin1")).chars().last(), Some('é'));
        assert_eq!(decode(b"<?xml version='1.0' encoding='iso-8859-1'?><a>\xe9</a>", "text/xml"), "<?xml version='1.0' encoding='iso-8859-1'?><a>é</a>");
        assert_eq!(decode(b"\xff\xfeh\0i\0", &format!("{ct}latin1")), "hi");
        assert_eq!(decode(b"\xef\xbb\xbf{}", "application/json"), "{}");
        // Cut in the middle of a letter, and unknown names.
        assert!(decode(&"Việt".as_bytes()[..4], "text/html").starts_with("Vi"));
        assert_eq!(decode("ế".as_bytes(), &format!("{ct}x-unknown")), "ế");
        assert_eq!(decode(b"", &format!("{ct}gbk")), "");
    }

    #[test]
    fn json_is_readable_and_unchanged() {
        let raw = r#"{"z":1.50,"a":{"long":"a text that is long enough to make this object go over the line, with a \" in it","n":12345678901234567890123},"list":[1,2,[]],"e":{},"vi":"\u0110\u00e0 N\u1eb5ng \ud83d\ude00 \u0022 \n"}"#;
        let p = pretty_json(raw).unwrap();
        assert_eq!(
            p,
            "{\n  \"z\": 1.50,\n  \"a\": {\n    \"long\": \"a text that is long enough to make this object go over the line, with a \\\" in it\",\n    \"n\": 12345678901234567890123\n  },\n  \"list\": [1, 2, []],\n  \"e\": {},\n  \"vi\": \"Đà Nẵng 😀 \\u0022 \\n\"\n}"
        );
        assert_eq!(serde_json::from_str::<serde_json::Value>(&p).unwrap(), serde_json::from_str::<serde_json::Value>(raw).unwrap());
        assert_eq!(pretty_json("[1, 2]").as_deref(), Some("[1, 2]"));
        assert_eq!(pretty_json(" \"x\" ").as_deref(), Some("\"x\""));
        assert!(pretty_json("{\"a\":1} x").is_none() && pretty_json("<html>").is_none());
        let nested = |deep: usize| format!("{}\"{}\"{}", "[".repeat(deep), "x".repeat(120), "]".repeat(deep));
        assert!(pretty_json(&nested(30)).unwrap().contains(&format!("\n{}\"xxx", "  ".repeat(30))));
        assert!(pretty_json(&nested(20_000)).is_none() && pretty_json(&"[".repeat(20_000)).is_none());
        // Half an escape at the end of a string is left alone.
        assert_eq!(pretty_json(r#"["\\u12","\ud83d"]"#).map(|p| p.contains("\\\\u12")), None.or(pretty_json(r#"["\\u12"]"#).map(|p| p.contains("\\\\u12"))));
    }

    #[test]
    fn feeds_become_lists() {
        let rss = r#"<?xml version="1.0"?><rss version="2.0" xmlns:content="c"><channel><title>Tin mới</title><link>https://b.vn</link><item><title><![CDATA[Cầu & đường]]></title><link>https://b.vn/1</link><pubDate>Sat, 12 Dec 2026 07:30:00 +0700</pubDate><description><![CDATA[<a href="x"><img src="y"></a>Mở cửa <b>sáng nay</b>]]></description></item><item><title>Two &amp; three</title><guid>https://b.vn/2</guid><content:encoded>&lt;p&gt;Long&nbsp;text&lt;/p&gt;</content:encoded></item></channel></rss>"#;
        let (title, list) = feed(rss).unwrap();
        assert_eq!(title, "Tin mới");
        assert_eq!(list, "1. [Cầu & đường](https://b.vn/1) (Sat, 12 Dec 2026 07:30:00 +0700)\n   Mở cửa sáng nay\n2. [Two & three](https://b.vn/2)\n   Long text");
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>Releases</title><link href="https://g.h/self" rel="self"/><entry><title>v1.2</title><link rel="edit" href="https://g.h/e"/><link rel="alternate" href="https://g.h/v1.2"/><updated>2026-12-01T00:00:00Z</updated><content type="html">&lt;ul&gt;&lt;li&gt;Fixes&lt;/li&gt;&lt;/ul&gt;</content></entry></feed>"#;
        assert_eq!(feed(atom).unwrap(), ("Releases".into(), "1. [v1.2](https://g.h/v1.2) (2026-12-01T00:00:00Z)\n   Fixes".into()));
        assert!(feed("<html><body>x</body></html>").is_none());
        assert!(feed("<rss><channel><title>x</title><item><title>cut").is_some());
    }

    const PAGE: &str = "Intro to the client.\n\n## Install\n\nRun this:\n\n```sh\nnpm i kestrel\n```\n\n## Options\n\nAll options of the client.\n\n| Name | Meaning |\n|---|---|\n| retries | How often a request is tried again |\n| timeout | Seconds until it gives up |\n\n### Giá vé\n\nNgười lớn trả 20.000 đồng.\n\nTrẻ em đi miễn phí.\n\n## Limits\n\n- at most 50 requests\n- at most 5 retries\n  in one minute\n- no proxies";

    #[test]
    fn a_window_of_lines() {
        let lines: Vec<&str> = PAGE.lines().collect();
        let (text, last) = window(&lines, 1, 2_000, 60);
        assert_eq!((text.as_str(), last), ("Intro to the client.\n\n## Install\n\nRun this:", 6));
        assert_eq!(window(&lines, 5, 3, 1_000), ("Run this:".to_string(), 6));
        // A code block that is cut stays a code block on both sides.
        assert_eq!(window(&lines, 5, 4, 1_000).0, "Run this:\n\n```sh\nnpm i kestrel\n```");
        assert_eq!(window(&lines, 8, 1, 1_000).0, "```sh\nnpm i kestrel\n```");
        assert_eq!(window(&lines, 900, 5, 1_000), (String::new(), 899));
        // One line that is longer than the room, with letters of several bytes.
        let long = "ế".repeat(500);
        let (text, last) = window(&[&long], 1, 10, 100);
        assert!(text.starts_with("ếế") && text.ends_with("[467 more characters in this line]") && last == 1, "{text}");
    }

    #[test]
    fn headings_further_on() {
        let lines: Vec<&str> = PAGE.lines().collect();
        assert_eq!(outline(&lines, 5), "11 Options · 20 Giá vé · 26 Limits");
        assert_eq!(outline(&["# [Docs](https://a.b/c) x", "```", "# no", "```"], 0), "1 Docs x");
        let many: Vec<String> = (0..60).map(|i| format!("{} H{i}", if i % 6 == 0 { "##" } else { "###" })).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(outline(&many, 0).matches('·').count(), 9);
    }

    #[test]
    fn a_heading_full_of_links() {
        for (heading, want) in [
            ("Cài đặt", "Cài đặt"),
            ("[Docs](https://a.b/c) x", "Docs x"),
            ("[Một](/1) · [Hai](/2) và [ba](/3)", "Một · Hai và ba"),
            // A picture in a link, a bracket that is none, and links that do not end.
            ("[![Logo](/a.png)](/home) PUNI", "!Logo PUNI"),
            ("Array[0] and more", "Array[0] and more"),
            ("[a](b) [c](d", "a [c](d"),
            ("a](b) c", "a](b) c"),
            ("[[x]](y) z", "[x] z"),
            ("[](#top)Giá", "Giá"),
            ("", ""),
        ] {
            assert_eq!(without_links(heading), want, "{heading}");
        }
        // As many as fit into a page: each one had the whole line written anew.
        const MANY: usize = 200_000;
        let from = std::time::Instant::now();
        let line = format!("# {}", "[a](b)".repeat(MANY));
        assert_eq!(outline(&[&line], 0), format!("1 {}…", "a".repeat(80)));
        let open = format!("# {}{}", "[".repeat(MANY), "x](b)".repeat(MANY));
        assert!(outline(&[&open], 0).starts_with("1 xxx"));
        assert!(from.elapsed() < std::time::Duration::from_secs(5), "{:?}", from.elapsed());
    }

    #[test]
    fn passages_about_something() {
        let lines: Vec<&str> = PAGE.lines().collect();
        let f = |q: &str| passages(&lines, q, 5_000).map(|f| f.text).unwrap_or_default();
        // A table row brings its header, a list item its neighbours.
        assert_eq!(f("retries"), "[line 13, under: Options]\nAll options of the client.\n\n| Name | Meaning |\n|---|---|\n| retries | How often a request is tried again |\n| timeout | Seconds until it gives up |\n\n[line 28, under: Limits]\n- at most 50 requests\n- at most 5 retries\n  in one minute\n- no proxies");
        // Without accents, its words in the heading and below it.
        assert_eq!(f("gia ve nguoi lon"), "[line 20, under: Options > Giá vé]\n### Giá vé\n\nNgười lớn trả 20.000 đồng.\n\nTrẻ em đi miễn phí.");
        // A heading brings what stands below it.
        assert_eq!(f("options"), "[line 11, under: Options]\n## Options\n\nAll options of the client.\n\n| Name | Meaning |\n|---|---|\n| retries | How often a request is tried again |\n| timeout | Seconds until it gives up |");
        assert!(f("npm i").starts_with("[line 5, under: Install]\nRun this:\n\n```sh\nnpm i kestrel\n```"), "{}", f("npm i"));
        assert!(passages(&lines, "kubernetes", 5_000).is_none());
        assert!(passages(&[], "x", 5_000).is_none());
    }

    #[test]
    fn long_pieces_are_cut_around_the_hit() {
        let long = format!("{}The needle is here. {}", "Some words that say nothing. ".repeat(200), "More of the same kind. ".repeat(200));
        let f = passages(&[&long], "needle", 5_000).unwrap();
        assert!(f.text.contains("The needle is here.") && f.text.len() < 700, "{}", f.text);
        let code: String = format!("```\n{}let needle = 1;\n{}```", "x();\n".repeat(150), "y();\n".repeat(150));
        let lines: Vec<&str> = code.lines().collect();
        let f = passages(&lines, "needle", 5_000).unwrap();
        assert!(f.text.contains("let needle = 1;\ny();") && f.text.len() < 200, "{}", f.text);
        // Room for a few of many.
        let many: Vec<String> = (0..80).flat_map(|i| [format!("Point {i} about the needle. {}", "Text. ".repeat(80)), String::new()]).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let f = passages(&many, "needle", 3_000).unwrap();
        assert!(f.all == 80 && f.shown >= 3 && f.text.len() < 4_000, "{} {} {}", f.all, f.shown, f.text.len());
    }
}
