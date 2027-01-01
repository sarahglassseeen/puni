//! Markdown → Telegram HTML, plain-text previews for streaming, and
//! splitting so every message fits Telegram's 4096 UTF-16 unit limit.

use punibot_core::channels::text::{escape_html, open_fence, split_message};
use regex::{Captures, Regex};
use std::collections::VecDeque;
use std::sync::OnceLock;

/// Telegram's message limit, in UTF-16 code units.
pub const MAX_LEN: usize = 4096;
/// Raw Markdown is split at this size (rendered HTML may grow).
pub const MD_LEN: usize = 4000;

macro_rules! re {
    ($s:expr) => {{
        static R: OnceLock<Regex> = OnceLock::new();
        R.get_or_init(|| Regex::new($s).expect("valid regex"))
    }};
}

pub fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The fence (``` or ~~~, possibly longer) a line opens, if any. A backtick
/// fence whose info string has a backtick is inline code, not a fence.
fn opening_fence(line: &str) -> Option<String> {
    let t = line.trim_start_matches([' ', '\t']);
    let ch = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|&c| c == ch).count();
    if n < 3 || (ch == '`' && t[n..].contains('`')) {
        return None;
    }
    Some(t[..n].to_string())
}

/// A line holding only a run of the fence character at least as long.
fn closes_fence(line: &str, fence: &str) -> bool {
    let c = line.trim();
    let ch = fence.chars().next().unwrap_or('`');
    !c.is_empty() && c.len() >= fence.len() && c.chars().all(|x| x == ch)
}

/// Replace fenced code blocks (and one-line ```code```) with `rep(code)`.
fn replace_fenced_code(text: &str, rep: &mut dyn FnMut(&str) -> String) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if let Some(fence) = opening_fence(lines[i]) {
            if let Some(j) = (i + 1..lines.len()).find(|&j| closes_fence(lines[j], &fence)) {
                let code: String = lines[i + 1..j].iter().map(|l| format!("{l}\n")).collect();
                out.push(rep(&code));
                i = j + 1;
                continue;
            }
        }
        out.push(lines[i].to_string());
        i += 1;
    }
    let joined = out.join("\n");
    // (No backtick in the name of the language: in "```a```" and, some lines on,
    // "```b```" what stands between the two is no code, and `a` no language.)
    re!(r"```(?:[^`\n]*\n)?([\s\S]*?)```").replace_all(&joined, |c: &Captures| rep(&c[1])).into_owned()
}

/// `_italic_`, but not underscores inside identifiers such as `some_var_name`.
fn replace_italic(text: &str, wrap: &dyn Fn(&str) -> String) -> String {
    let re = re!(r"_([^_]+)_");
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut from = 0;
    while let Some(c) = re.captures_at(text, from) {
        let (Some(m), Some(inner)) = (c.get(0), c.get(1)) else { break };
        let before_ok = !text[..m.start()].chars().next_back().is_some_and(|ch| ch.is_ascii_alphanumeric());
        let after_ok = !text[m.end()..].chars().next().is_some_and(|ch| ch.is_ascii_alphanumeric());
        if before_ok && after_ok {
            out.push_str(&text[pos..m.start()]);
            out.push_str(&wrap(inner.as_str()));
            pos = m.end();
            from = m.end();
        } else {
            from = m.start() + 1;
        }
    }
    out.push_str(&text[pos..]);
    out
}

fn strip_inline_md(s: &str) -> String {
    let s = re!(r"\*\*(.+?)\*\*").replace_all(s, "$1");
    let s = re!(r"__(.+?)__").replace_all(&s, "$1");
    let s = re!(r"~~(.+?)~~").replace_all(&s, "$1");
    let s = re!(r"`([^`]+)`").replace_all(&s, "$1");
    s.trim().to_string()
}

/// Display width: East Asian wide characters take two columns.
fn width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let c = c as u32;
            let wide = matches!(c, 0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F
                | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD);
            if wide { 2 } else { 1 }
        })
        .sum()
}

/// A Markdown table as aligned monospace text (Telegram has no tables).
/// Returns the lines unchanged when they are not a table.
fn render_table(lines: &[&str]) -> String {
    let sep = re!(r"^:?-+:?$");
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut has_sep = false;
    for line in lines {
        let cells: Vec<String> = line.trim().trim_matches('|').split('|').map(strip_inline_md).collect();
        if cells.iter().filter(|c| !c.is_empty()).all(|c| sep.is_match(c)) {
            has_sep = true;
            continue;
        }
        rows.push(cells);
    }
    if rows.is_empty() || !has_sep {
        return lines.join("\n");
    }
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0);
    for r in rows.iter_mut() {
        r.resize(ncols, String::new());
    }
    let widths: Vec<usize> = (0..ncols).map(|c| rows.iter().map(|r| width(&r[c])).max().unwrap_or(0)).collect();
    let line = |cells: &[String]| {
        cells.iter().zip(&widths).map(|(c, w)| format!("{c}{}", " ".repeat(w.saturating_sub(width(c))))).collect::<Vec<_>>().join("  ")
    };
    let mut out = vec![line(&rows[0])];
    out.push(widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("  "));
    out.extend(rows[1..].iter().map(|r| line(r)));
    out.join("\n")
}

/// Convert the Markdown models write into the HTML subset Telegram accepts:
/// code blocks, inline code, bold, italic, strikethrough, links, headings
/// (bold), lists (bullets), blockquotes and tables (as monospace text).
/// Everything else is escaped.
pub fn markdown_to_html(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut blocks: Vec<String> = Vec::new();
    let text = replace_fenced_code(text, &mut |code| {
        blocks.push(code.to_string());
        format!("\x00CB{}\x00", blocks.len() - 1)
    });

    // Tables and blockquotes work on whole lines.
    let lines: Vec<&str> = text.split('\n').collect();
    let table_row = re!(r"^\s*\|.+\|");
    let mut rebuilt: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        if table_row.is_match(lines[i]) {
            let start = i;
            while i < lines.len() && table_row.is_match(lines[i]) {
                i += 1;
            }
            let tbl = &lines[start..i];
            let rendered = render_table(tbl);
            if rendered != tbl.join("\n") {
                blocks.push(rendered);
                rebuilt.push(format!("\x00CB{}\x00", blocks.len() - 1));
            } else {
                rebuilt.extend(tbl.iter().map(|s| s.to_string()));
            }
        } else if lines[i].starts_with('>') {
            let start = rebuilt.len();
            while i < lines.len() && lines[i].starts_with('>') {
                rebuilt.push(lines[i][1..].trim_start().to_string());
                i += 1;
            }
            rebuilt[start].insert_str(0, "\x00QB\x00");
            if let Some(last) = rebuilt.last_mut() {
                last.push_str("\x00QE\x00");
            }
        } else {
            rebuilt.push(lines[i].to_string());
            i += 1;
        }
    }
    let text = rebuilt.join("\n");

    let mut inline: Vec<String> = Vec::new();
    let text = re!(r"`([^`]+)`")
        .replace_all(&text, |c: &Captures| {
            inline.push(c[1].to_string());
            format!("\x00IC{}\x00", inline.len() - 1)
        })
        .into_owned();
    let text = re!(r"(?m)^#{1,6}\s+(.+)$").replace_all(&text, "\x00HB\x00${1}\x00HE\x00");
    let text = escape_html(&text);

    // Format the link label but not the URL (`__init__.py` stays literal).
    let mut urls: Vec<String> = Vec::new();
    let text = re!(r"\[([^\]]+)\]\(([^)]+)\)")
        .replace_all(&text, |c: &Captures| {
            urls.push(c[2].replace('"', "&quot;"));
            format!("<a href=\"\x00LK{}\x00\">{}</a>", urls.len() - 1, &c[1])
        })
        .into_owned();
    let text = re!(r"\*\*(.+?)\*\*").replace_all(&text, "<b>$1</b>");
    let text = re!(r"__(.+?)__").replace_all(&text, "<b>$1</b>");
    let text = replace_italic(&text, &|s| format!("<i>{s}</i>"));
    let text = re!(r"~~(.+?)~~").replace_all(&text, "<s>$1</s>");
    let text = re!(r"(?m)^[-*]\s+").replace_all(&text, "• ");
    let mut text = re!(r"(?m)^(\d+)\.\s+").replace_all(&text, "${1}. ").into_owned();

    for (i, url) in urls.iter().enumerate() {
        text = text.replace(&format!("\x00LK{i}\x00"), url);
    }
    for (i, code) in inline.iter().enumerate() {
        text = text.replace(&format!("\x00IC{i}\x00"), &format!("<code>{}</code>", escape_html(code)));
    }
    for (i, code) in blocks.iter().enumerate() {
        text = text.replace(&format!("\x00CB{i}\x00"), &format!("<pre><code>{}</code></pre>", escape_html(code)));
    }
    text.replace("\x00HB\x00", "<b>")
        .replace("\x00HE\x00", "</b>")
        .replace("\x00QB\x00", "<blockquote>")
        .replace("\x00QE\x00", "</blockquote>")
}

/// Markdown reduced to readable plain text (previews while streaming).
pub fn strip_markdown(text: &str) -> String {
    let text = replace_fenced_code(text, &mut |code| code.to_string());
    let text = re!(r"(?m)^#{1,6}\s+(.+)$").replace_all(&text, "$1");
    let text = re!(r"(?m)^>\s*(.*)$").replace_all(&text, "$1");
    let text = re!(r"\*\*(.+?)\*\*").replace_all(&text, "$1");
    let text = re!(r"__(.+?)__").replace_all(&text, "$1");
    let text = replace_italic(&text, &|s| s.to_string());
    let text = re!(r"~~(.+?)~~").replace_all(&text, "$1");
    let text = re!(r"`([^`]+)`").replace_all(&text, "$1");
    let text = re!(r"\[([^\]]+)\]\([^)]+\)").replace_all(&text, "$1");
    let text = re!(r"(?m)^[-*]\s+").replace_all(&text, "• ");
    re!(r"(?m)^(\d+)\.\s+").replace_all(&text, "${1}. ").into_owned()
}

/// One message: the Markdown source and its HTML (`None`: send as plain text).
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub md: String,
    pub html: Option<String>,
}

/// Split Markdown into messages whose rendered HTML fits Telegram's limit.
/// Markdown expands when rendered (tags, entities), so a chunk that is too
/// long after rendering is split again with a smaller budget.
pub fn html_chunks(md: &str) -> Vec<Chunk> {
    let mut pending: VecDeque<String> = split_message(md, MD_LEN, true).into();
    let mut out = Vec::new();
    while let Some(chunk) = pending.pop_front() {
        if chunk.trim().is_empty() {
            continue;
        }
        let html = markdown_to_html(&chunk);
        let hu = units(&html);
        if hu <= MAX_LEN {
            out.push(Chunk { md: chunk, html: Some(html) });
            continue;
        }
        let next = (units(&chunk) * MAX_LEN / hu).saturating_sub(8);
        let parts = if next >= 64 { split_message(&chunk, next, true) } else { vec![chunk.clone()] };
        if parts.len() <= 1 {
            out.push(Chunk { md: chunk, html: None });
            continue;
        }
        for p in parts.into_iter().rev() {
            pending.push_front(p);
        }
    }
    out
}

/// Tool hints: one expandable quote per message.
pub fn tool_hint_chunks(text: &str) -> Vec<Chunk> {
    split_message(text, MD_LEN - 100, true)
        .into_iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| Chunk { html: Some(format!("<blockquote expandable>{}</blockquote>", escape_html(&p))), md: p })
        .collect()
}

/// Where to cut `seg` so the head has at most `max` units: a blank line,
/// a line break or a space in the last two thirds, else a hard cut. Never 0
/// for non-empty text.
pub fn cut_point(seg: &str, max: usize) -> usize {
    let mut used = 0;
    let mut end = seg.len();
    for (i, c) in seg.char_indices() {
        if used + c.len_utf16() > max {
            end = i;
            break;
        }
        used += c.len_utf16();
    }
    let head = &seg[..end];
    let min = end / 3;
    let cut = head
        .rfind("\n\n")
        .filter(|&i| i > min)
        .or_else(|| head.rfind('\n').filter(|&i| i > min))
        .or_else(|| head.rfind(' ').filter(|&i| i > min))
        .unwrap_or(end);
    if cut == 0 { seg.chars().next().map(char::len_utf8).unwrap_or(0) } else { cut }
}

/// Close a code block left open in `piece`; returns the closed piece and
/// the fence line to reopen in the next message ("" when none).
pub fn close_fence(piece: &str) -> (String, String) {
    match open_fence(piece) {
        Some((close, again)) => (format!("{piece}{close}"), format!("{again}\n")),
        None => (piece.trim_end().to_string(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_become_bold_and_survive_escaping() {
        assert_eq!(markdown_to_html("# Title"), "<b>Title</b>");
        assert_eq!(markdown_to_html("### Deep"), "<b>Deep</b>");
        assert_eq!(markdown_to_html("# A < B & C > D"), "<b>A &lt; B &amp; C &gt; D</b>");
    }

    #[test]
    fn fenced_code_is_escaped_and_kept_literal() {
        assert_eq!(
            markdown_to_html("Run:\n~~~python\n# setup\ndef __init__(self): pass\n~~~\nDone"),
            "Run:\n<pre><code># setup\ndef __init__(self): pass\n</code></pre>\nDone"
        );
        assert_eq!(markdown_to_html("```py\na < b && __raw__\n```"), "<pre><code>a &lt; b &amp;&amp; __raw__\n</code></pre>");
        assert_eq!(
            markdown_to_html("Example:\n````markdown\n```python\nx = a * b\n```\n**raw**\n````\nAfter **bold**"),
            "Example:\n<pre><code>```python\nx = a * b\n```\n**raw**\n</code></pre>\nAfter <b>bold</b>"
        );
        assert_eq!(markdown_to_html("Use ```ls -la``` now"), "Use <pre><code>ls -la</code></pre> now");
        assert_eq!(markdown_to_html("Use ```<tag>``` here"), "Use <pre><code>&lt;tag&gt;</code></pre> here");
        assert_eq!(markdown_to_html("```c++\nint main() { return 0; }\n```"), "<pre><code>int main() { return 0; }\n</code></pre>");
    }

    /// The first command was lost, and the words between the two became code.
    #[test]
    fn blocks_on_one_line_keep_their_words() {
        let text = "Run\n```npm install```\nthen\n```npm start``` **now**";
        assert_eq!(markdown_to_html(text), "Run\n<pre><code>npm install</code></pre>\nthen\n<pre><code>npm start</code></pre> <b>now</b>");
        assert_eq!(strip_markdown(text), "Run\nnpm install\nthen\nnpm start now");
        // They leave no block open where a long answer is cut.
        assert_eq!(close_fence("Run\n```npm install```\nthen"), ("Run\n```npm install```\nthen".to_string(), String::new()));
        assert_eq!(close_fence("```npm i```\n```sh\nls").1, "```sh\n");
        // The language of a block that ends behind its last line still goes.
        assert_eq!(markdown_to_html("See ```sh\nls -la```"), "See <pre><code>ls -la</code></pre>");
    }

    #[test]
    fn inline_formatting_lists_and_quotes() {
        let html = markdown_to_html("# Overview\n\n- bullet one\n* bullet two\n\n1.   step one\n2. step two\n\n**bold text**");
        assert!(html.contains("<b>Overview</b>"));
        assert!(html.contains("• bullet one\n• bullet two"));
        assert!(html.contains("1. step one\n2. step two"));
        assert!(html.contains("<b>bold text</b>"));
        assert_eq!(markdown_to_html("_it_ and some_var_name and ~~gone~~ and `a<b`"), "<i>it</i> and some_var_name and <s>gone</s> and <code>a&lt;b</code>");
        assert_eq!(markdown_to_html("> quoted **one**\n> two\nafter"), "<blockquote>quoted <b>one</b>\ntwo</blockquote>\nafter");
    }

    #[test]
    fn links_keep_urls_literal() {
        assert_eq!(
            markdown_to_html("[init](https://github.com/o/r/blob/main/pkg/__init__.py)"),
            "<a href=\"https://github.com/o/r/blob/main/pkg/__init__.py\">init</a>"
        );
        assert_eq!(markdown_to_html("[x](https://example.com/a**b**c~~d~~)"), "<a href=\"https://example.com/a**b**c~~d~~\">x</a>");
        assert_eq!(markdown_to_html("[q](https://example.com/?q=\"x\"&y=1)"), "<a href=\"https://example.com/?q=&quot;x&quot;&amp;y=1\">q</a>");
        assert_eq!(markdown_to_html("[**bold** _it_](https://example.com/a_b_c)"), "<a href=\"https://example.com/a_b_c\"><b>bold</b> <i>it</i></a>");
    }

    #[test]
    fn tables_become_monospace_blocks() {
        let html = markdown_to_html("| a | bb |\n|---|---|\n| **x** | y |");
        assert_eq!(html, "<pre><code>a  bb\n─  ──\nx  y </code></pre>");
        assert_eq!(markdown_to_html("| not a table |"), "| not a table |");
    }

    #[test]
    fn strip_markdown_for_previews() {
        assert_eq!(strip_markdown("**bold** and _italic_ and ~~struck~~"), "bold and italic and struck");
        assert_eq!(strip_markdown("## Title\nBody"), "Title\nBody");
        assert_eq!(strip_markdown("~~~bash\nls\n~~~\nDone"), "ls\n\nDone");
        assert_eq!(strip_markdown("[click here](https://example.com)"), "click here");
        assert_eq!(strip_markdown("- item a\n1. item b"), "• item a\n1. item b");
        assert_eq!(strip_markdown("Use ```<tag>``` here"), "Use <tag> here");
    }

    #[test]
    fn html_chunks_fit_the_limit_even_when_html_grows() {
        // `&` triples in size once escaped.
        let text = "a & b ".repeat(2000);
        let chunks = html_chunks(&text);
        assert!(chunks.len() >= 3);
        for c in &chunks {
            assert!(units(c.html.as_deref().unwrap_or(&c.md)) <= MAX_LEN);
        }
        let long = (0..200).map(|i| format!("Paragraph {i} 😀 {}", "word ".repeat(20))).collect::<Vec<_>>().join("\n\n");
        for c in html_chunks(&long) {
            assert!(units(c.html.as_deref().unwrap()) <= MAX_LEN);
        }
    }

    #[test]
    fn cut_and_close_fences() {
        let seg = format!("intro\n```rust\n{}", "let x = 1;\n".repeat(50));
        let cut = cut_point(&seg, 100);
        assert!(cut > 0 && units(&seg[..cut]) <= 100);
        let (piece, reopen) = close_fence(&seg[..cut]);
        assert!(piece.ends_with("\n```"));
        assert_eq!(reopen, "```rust\n");
        assert_eq!(close_fence("plain "), ("plain".to_string(), String::new()));
        // Code on the line of the fence is not said again, and shown where it stands.
        let (piece, reopen) = close_fence(&format!("```{}", "x".repeat(3_000)));
        assert_eq!((markdown_to_html(&piece), reopen.as_str()), (format!("<pre><code>{}</code></pre>", "x".repeat(3_000)), "```\n"));
    }

    /// Of a long block on one line every letter arrives, once.
    #[test]
    fn a_long_block_on_one_line_is_shown_whole() {
        let chunks = html_chunks(&format!("Chạy:\n```{}```\nxong", "x".repeat(9_000)));
        assert_eq!(chunks.len(), 3);
        let html: Vec<&str> = chunks.iter().map(|c| c.html.as_deref().unwrap()).collect();
        assert!(html.iter().all(|h| units(h) <= MAX_LEN && h.contains("<pre><code>")));
        assert_eq!(html.concat().matches('x').count(), 9_000 + 1);
    }
}
