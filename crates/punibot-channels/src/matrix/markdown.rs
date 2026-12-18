//! A small Markdown → HTML renderer for Matrix `formatted_body`.
//!
//! Covers what chat answers use (nanobot renders with mistune + nh3):
//! headings, paragraphs, fenced code, block quotes, nested lists, tables,
//! rules, and inline code, bold, italic, ~~strike~~, ^sup^, ~sub~, links,
//! autolinks and bare URLs. Every piece of source text is escaped, so raw
//! HTML in the model's answer is shown as text; links keep only http(s),
//! `matrix:` and `mailto:` targets and images only `mxc://` sources, which
//! is what nanobot's sanitizer allows. Line breaks inside a paragraph
//! become `<br />`, as Matrix clients do for typed messages.

const REL: &str = "noopener noreferrer";

/// HTML for `md`, or `None` when it is plain text (one paragraph, no markup).
pub fn to_html(md: &str) -> Option<String> {
    let lines: Vec<&str> = md.lines().collect();
    let html = blocks(&lines, false);
    let html = html.trim();
    if html.is_empty() {
        return None;
    }
    if let Some(inner) = html.strip_prefix("<p>").and_then(|s| s.strip_suffix("</p>")) {
        let plain = inner.replace("<br />", "");
        if !plain.contains('<') && !plain.contains('>') && !inner.contains("</p>") {
            return None;
        }
    }
    Some(html.to_string())
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|c| *c == ' ').count() + line.chars().take_while(|c| *c == '\t').count() * 4
}

fn fence_of(line: &str) -> Option<(String, &str)> {
    let t = line.trim_start();
    if indent_of(line) > 3 {
        return None;
    }
    for ch in ['`', '~'] {
        let n = t.chars().take_while(|c| *c == ch).count();
        if n >= 3 {
            return Some((ch.to_string().repeat(n), t[n..].trim()));
        }
    }
    None
}

fn is_rule(line: &str) -> bool {
    let t: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    t.len() >= 3 && ["-", "*", "_"].iter().any(|m| t.chars().all(|c| c.to_string() == *m)) && indent_of(line) <= 3
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start();
    let n = t.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&n) && (t.len() == n || t[n..].starts_with(' ')) && indent_of(line) <= 3 {
        let text = t[n..].trim().trim_end_matches('#').trim_end();
        return Some((n, text));
    }
    None
}

/// Spaces between a list marker and the item text (1 when 0 or more than 4).
fn item_pad(rest: &str) -> usize {
    let pad = rest.len() - rest.trim_start_matches(' ').len();
    if (1..=4).contains(&pad) { pad } else { 1 }
}

/// `(indent, ordered, start number, content offset)` of a list item line.
fn list_item(line: &str) -> Option<(usize, bool, u64, usize)> {
    let ind = indent_of(line);
    let t = line.trim_start();
    let lead = line.len() - t.len();
    let mut chars = t.char_indices();
    let (_, c) = chars.next()?;
    if matches!(c, '-' | '*' | '+') {
        let rest = &t[1..];
        if rest.starts_with(' ') || rest.is_empty() {
            return Some((ind, false, 1, lead + 1 + item_pad(rest)));
        }
        return None;
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=9).contains(&digits) {
        let after = &t[digits..];
        if (after.starts_with(". ") || after.starts_with(") ")) || after == "." || after == ")" {
            return Some((ind, true, t[..digits].parse().unwrap_or(1), lead + digits + 1 + item_pad(&after[1..])));
        }
    }
    None
}

fn table_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    // Split on `|` not escaped and not inside backticks.
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut code = false;
    let mut prev = '\0';
    for c in t.chars() {
        if c == '`' {
            code = !code;
        }
        if c == '|' && !code && prev != '\\' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
        prev = c;
    }
    cells.push(cur.trim().to_string());
    cells
}

fn is_table_delim(line: &str) -> bool {
    let t = line.trim();
    t.contains('-')
        && t.contains('|')
        && table_cells(t).iter().all(|c| {
            let c = c.trim_matches(':');
            !c.is_empty() && c.chars().all(|x| x == '-')
        })
}

fn starts_block(lines: &[&str], i: usize) -> bool {
    let l = lines[i];
    l.trim().is_empty()
        || fence_of(l).is_some()
        || heading(l).is_some()
        || is_rule(l)
        || l.trim_start().starts_with('>')
        || list_item(l).is_some()
        || (l.contains('|') && lines.get(i + 1).is_some_and(|n| is_table_delim(n)))
}

/// Render block-level Markdown. `tight` drops `<p>` around paragraphs (list items).
fn blocks(lines: &[&str], tight: bool) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some((fence, info)) = fence_of(line) {
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() {
                let t = lines[i].trim();
                if t.starts_with(&fence) && t.chars().all(|c| c == fence.chars().next().unwrap_or('`')) {
                    i += 1;
                    break;
                }
                code.push(lines[i]);
                i += 1;
            }
            let lang: String = info.split_whitespace().next().unwrap_or("").chars().filter(|c| c.is_alphanumeric() || "-_+#.".contains(*c)).collect();
            let class = if lang.is_empty() || lang.starts_with('_') { String::new() } else { format!(" class=\"language-{lang}\"") };
            let mut body = code.join("\n");
            if !code.is_empty() {
                body.push('\n');
            }
            out.push_str(&format!("<pre><code{class}>{}</code></pre>\n", escape(&body)));
            continue;
        }
        if let Some((n, text)) = heading(line) {
            out.push_str(&format!("<h{n}>{}</h{n}>\n", inline(text)));
            i += 1;
            continue;
        }
        if is_rule(line) {
            out.push_str("<hr />\n");
            i += 1;
            continue;
        }
        if line.trim_start().starts_with('>') {
            let mut inner = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let t = lines[i].trim_start()[1..].to_string();
                inner.push(t.strip_prefix(' ').map(str::to_string).unwrap_or(t));
                i += 1;
            }
            let refs: Vec<&str> = inner.iter().map(String::as_str).collect();
            out.push_str(&format!("<blockquote>\n{}</blockquote>\n", blocks(&refs, false)));
            continue;
        }
        if let Some((ind, ordered, start, _)) = list_item(line) {
            i = list(lines, i, ind, ordered, start, &mut out);
            continue;
        }
        if line.contains('|') && lines.get(i + 1).is_some_and(|n| is_table_delim(n)) {
            let head = table_cells(line);
            out.push_str("<table>\n<thead>\n<tr>\n");
            for h in &head {
                out.push_str(&format!("<th>{}</th>\n", inline(h)));
            }
            out.push_str("</tr>\n</thead>\n");
            i += 2;
            let mut body = String::new();
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                let cells = table_cells(lines[i]);
                body.push_str("<tr>\n");
                for k in 0..head.len() {
                    body.push_str(&format!("<td>{}</td>\n", inline(cells.get(k).map(String::as_str).unwrap_or(""))));
                }
                body.push_str("</tr>\n");
                i += 1;
            }
            if !body.is_empty() {
                out.push_str(&format!("<tbody>\n{body}</tbody>\n"));
            }
            out.push_str("</table>\n");
            continue;
        }
        // Paragraph: until a blank line or another block starts.
        let mut para = vec![line.trim()];
        i += 1;
        while i < lines.len() && !starts_block(lines, i) {
            para.push(lines[i].trim());
            i += 1;
        }
        let html = para.iter().map(|l| inline(l)).collect::<Vec<_>>().join("<br />\n");
        if tight {
            out.push_str(&html);
            out.push('\n');
        } else {
            out.push_str(&format!("<p>{html}</p>\n"));
        }
    }
    out
}

/// Render a list starting at `i`; returns the index after it.
fn list(lines: &[&str], mut i: usize, ind: usize, ordered: bool, start: u64, out: &mut String) -> usize {
    let tag = if ordered { "ol" } else { "ul" };
    if ordered && start != 1 {
        out.push_str(&format!("<ol start=\"{start}\">\n"));
    } else {
        out.push_str(&format!("<{tag}>\n"));
    }
    while i < lines.len() {
        let Some((ind2, ord2, _, offset)) = list_item(lines[i]) else { break };
        if ind2 != ind || ord2 != ordered {
            break;
        }
        let mut item: Vec<String> = vec![lines[i].get(offset..).unwrap_or("").to_string()];
        i += 1;
        // Continuation: indented lines (nested lists, wrapped text), blank lines inside.
        while i < lines.len() {
            let l = lines[i];
            if l.trim().is_empty() {
                if lines.get(i + 1).is_some_and(|n| !n.trim().is_empty() && indent_of(n) > ind) {
                    item.push(String::new());
                    i += 1;
                    continue;
                }
                break;
            }
            if indent_of(l) > ind {
                let strip = (ind + 2).min(indent_of(l));
                item.push(l.chars().skip(strip).collect());
                i += 1;
                continue;
            }
            if list_item(l).is_none() && !starts_block(lines, i) {
                item.push(l.trim().to_string());
                i += 1;
                continue;
            }
            break;
        }
        let refs: Vec<&str> = item.iter().map(String::as_str).collect();
        out.push_str(&format!("<li>{}</li>\n", blocks(&refs, true).trim_end()));
    }
    out.push_str(&format!("</{tag}>\n"));
    i
}

fn safe_href(url: &str) -> bool {
    let l = url.trim().to_ascii_lowercase();
    l.starts_with("https://") || l.starts_with("http://") || l.starts_with("matrix:") || l.starts_with("mailto:")
}

fn link(url: &str, label_html: &str) -> String {
    if safe_href(url) {
        format!("<a href=\"{}\" rel=\"{REL}\">{label_html}</a>", escape(url.trim()))
    } else {
        format!("<a rel=\"{REL}\">{label_html}</a>")
    }
}

/// End of a bare URL starting at `s[0]`: stop at whitespace or `<`, then
/// drop trailing punctuation and an unbalanced `)`.
fn bare_url_len(s: &str) -> usize {
    let mut end = s.find(|c: char| c.is_whitespace() || c == '<').unwrap_or(s.len());
    loop {
        let t = &s[..end];
        let Some(last) = t.chars().last() else { break };
        if ".,;:!?'\"*_~".contains(last) || (last == ')' && t.matches('(').count() < t.matches(')').count()) {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Find the closing `delim` for an emphasis run opening at `from`.
fn closing(s: &str, from: usize, delim: &str, allow_space: bool) -> Option<usize> {
    let inner_start = from + delim.len();
    let rest = s.get(inner_start..)?;
    if rest.starts_with(char::is_whitespace) || rest.starts_with(delim) {
        return None;
    }
    let mut search = 0;
    while let Some(p) = rest[search..].find(delim) {
        let at = search + p;
        let inner = &rest[..at];
        let after = rest[at + delim.len()..].chars().next();
        let ok = !inner.is_empty()
            && !inner.ends_with(char::is_whitespace)
            && (allow_space || !inner.contains(char::is_whitespace))
            // `**` must not close a `*` run.
            && !(delim.len() == 1 && after == delim.chars().next());
        if ok {
            return Some(inner_start + at);
        }
        search = at + delim.len();
    }
    None
}

/// Inline Markdown → HTML (escaped).
pub fn inline(s: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        let c = rest.chars().next().unwrap_or(' ');
        let prev = s[..i].chars().next_back();
        // Backslash escape.
        if c == '\\' {
            if let Some(n) = rest[1..].chars().next().filter(|n| n.is_ascii_punctuation()) {
                out.push_str(&escape(&n.to_string()));
                i += 1 + n.len_utf8();
                continue;
            }
        }
        // Code span.
        if c == '`' {
            let ticks = rest.chars().take_while(|c| *c == '`').count();
            let fence = "`".repeat(ticks);
            if let Some(end) = rest[ticks..].find(&fence) {
                let code = &rest[ticks..ticks + end];
                let code = if code.len() > 2 && code.starts_with(' ') && code.ends_with(' ') { &code[1..code.len() - 1] } else { code };
                out.push_str(&format!("<code>{}</code>", escape(code)));
                i += ticks * 2 + end;
                continue;
            }
            out.push_str(&fence);
            i += ticks;
            continue;
        }
        // Links and images: [label](url) / ![alt](src)
        if c == '[' || (c == '!' && rest[1..].starts_with('[')) {
            let img = c == '!';
            let open = if img { 1 } else { 0 };
            if let Some((label, url, len)) = parse_link(&rest[open..]) {
                if img {
                    if url.to_ascii_lowercase().starts_with("mxc://") {
                        out.push_str(&format!("<img src=\"{}\" alt=\"{}\" />", escape(&url), escape(&label)));
                    } else {
                        out.push_str(&link(&url, &escape(if label.is_empty() { &url } else { &label })));
                    }
                } else {
                    out.push_str(&link(&url, &inline(&label)));
                }
                i += open + len;
                continue;
            }
        }
        // <https://autolink>
        if c == '<' {
            if let Some(end) = rest.find('>') {
                let target = &rest[1..end];
                if safe_href(target) && !target.contains(char::is_whitespace) {
                    out.push_str(&link(target, &escape(target)));
                    i += end + 1;
                    continue;
                }
            }
        }
        // Bare URL.
        if (c == 'h' || c == 'H') && !prev.is_some_and(|p| p.is_alphanumeric()) {
            let lower = rest.get(..8).unwrap_or(rest).to_ascii_lowercase();
            if lower.starts_with("https://") || lower.starts_with("http://") {
                let n = bare_url_len(rest);
                let url = &rest[..n];
                if url.len() > 8 {
                    out.push_str(&link(url, &escape(url)));
                    i += n;
                    continue;
                }
            }
        }
        // Emphasis, strike, sup, sub.
        let runs: [(&str, &str, bool); 7] = [
            ("**", "strong", true),
            ("__", "strong", true),
            ("~~", "del", true),
            ("*", "em", true),
            ("_", "em", true),
            ("^", "sup", false),
            ("~", "sub", false),
        ];
        let mut done = false;
        for (delim, tag, spaces) in runs {
            if !rest.starts_with(delim) {
                continue;
            }
            // Intraword `_` is literal (snake_case).
            if delim.starts_with('_') && prev.is_some_and(|p| p.is_alphanumeric()) {
                break;
            }
            if let Some(end) = closing(s, i, delim, spaces) {
                let after = s[end + delim.len()..].chars().next();
                if delim.starts_with('_') && after.is_some_and(|a| a.is_alphanumeric()) {
                    continue;
                }
                out.push_str(&format!("<{tag}>{}</{tag}>", inline(&s[i + delim.len()..end])));
                i = end + delim.len();
                done = true;
                break;
            }
        }
        if done {
            continue;
        }
        // Plain character (copy a run of uninteresting bytes at once).
        let n = rest.find(|ch: char| "\\`[!<hH*_~^".contains(ch)).filter(|&n| n > 0).unwrap_or(c.len_utf8());
        out.push_str(&escape(&rest[..n]));
        i += n;
    }
    out
}

/// `[label](url "title")` at the start of `s`: (label, url, consumed bytes).
fn parse_link(s: &str) -> Option<(String, String, usize)> {
    if !s.starts_with('[') {
        return None;
    }
    let mut depth = 0;
    let mut close = None;
    for (k, ch) in s.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(k);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let after = &s[close + 1..];
    if !after.starts_with('(') {
        return None;
    }
    let mut depth = 0;
    let mut end = None;
    for (k, ch) in after.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(k);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    let inside = after[1..end].trim();
    let url = inside.split_whitespace().next().unwrap_or("").trim_start_matches('<').trim_end_matches('>');
    Some((s[1..close].to_string(), url.to_string(), close + 1 + end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_has_no_html() {
        assert_eq!(to_html("hello world"), None);
        assert_eq!(to_html("a & b < c"), None);
        assert_eq!(to_html("line one\nline two"), None);
        assert_eq!(to_html(""), None);
    }

    #[test]
    fn headings_lists_and_tables() {
        let html = to_html("# Headline\n\n- [x] done\n\n| A | B |\n| - | - |\n| 1 | 2 |").unwrap();
        assert!(html.contains("<h1>Headline</h1>"), "{html}");
        assert!(html.contains("<li>[x] done</li>"), "{html}");
        assert!(html.contains("<table>"), "{html}");
        assert!(html.contains("<th>A</th>") && html.contains("<td>2</td>"), "{html}");
    }

    #[test]
    fn inline_styles() {
        let html = to_html("*Hello* **World** ~~old~~ `a<b>` x^2^ H~2~O").unwrap();
        assert_eq!(html, "<p><em>Hello</em> <strong>World</strong> <del>old</del> <code>a&lt;b&gt;</code> x<sup>2</sup> H<sub>2</sub>O</p>");
    }

    #[test]
    fn links_are_filtered() {
        let html = to_html("Visit https://example.com and x^2^ plus H~2~O.").unwrap();
        assert!(html.contains("<a href=\"https://example.com\" rel=\"noopener noreferrer\">https://example.com</a> and"), "{html}");
        assert!(html.contains("<sup>2</sup>") && html.contains("<sub>2</sub>"));
        let bad = to_html("[click](javascript:alert(1))").unwrap();
        assert!(!bad.contains("javascript:") && bad.contains("<a") && !bad.contains("href="), "{bad}");
        let ok = to_html("[docs](https://x.org/a_(b)) and <mailto:me@x.org>").unwrap();
        assert!(ok.contains("href=\"https://x.org/a_(b)\""), "{ok}");
        assert!(ok.contains("href=\"mailto:me@x.org\""), "{ok}");
    }

    #[test]
    fn raw_html_is_escaped() {
        let html = to_html("**x** <script>alert(1)</script> <a onclick=\"e()\">y</a>").unwrap();
        assert!(!html.contains("<script>") && !html.contains("<a onclick"), "{html}");
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn code_blocks_and_quotes() {
        let html = to_html("Intro:\n```rust\nfn main() { a < b }\n```\n> quoted *text*\n\n1. one\n2. two\n   - nested\n\n---").unwrap();
        assert!(html.contains("<pre><code class=\"language-rust\">fn main() { a &lt; b }\n</code></pre>"), "{html}");
        assert!(html.contains("<blockquote>\n<p>quoted <em>text</em></p>\n</blockquote>"), "{html}");
        assert!(html.contains("<ol>\n<li>one</li>\n<li>two\n<ul>\n<li>nested</li>\n</ul></li>\n</ol>"), "{html}");
        assert!(html.ends_with("<hr />"));
        let ol = to_html("3. three\n4. four").unwrap();
        assert!(ol.starts_with("<ol start=\"3\">"), "{ol}");
    }

    #[test]
    fn snake_case_and_mxc_images() {
        assert_eq!(to_html("call read_file_now please"), None);
        let html = to_html("![cat](mxc://matrix.org/abc) ![web](https://x.org/a.png)").unwrap();
        assert!(html.contains("<img src=\"mxc://matrix.org/abc\" alt=\"cat\" />"), "{html}");
        assert!(html.contains("<a href=\"https://x.org/a.png\""), "{html}");
    }

    #[test]
    fn paragraph_line_breaks() {
        assert_eq!(to_html("**a**\nb").unwrap(), "<p><strong>a</strong><br />\nb</p>");
    }
}
