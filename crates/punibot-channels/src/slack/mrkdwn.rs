//! Markdown → Slack mrkdwn, following nanobot's `_to_mrkdwn` (built on
//! `slackify_markdown` plus fixes): headings and `**bold**` become `*bold*`,
//! `*italic*` becomes `_italic_`, `~~x~~` becomes `~x~`, links become
//! `<url|text>`, bullets become `•`, tables outside code fences become
//! "*Header*: cell" lists, and `&`, `<`, `>` are escaped except in Slack's
//! own `<…>` tokens and bare URLs. Code (fenced and inline) is kept.

use regex::{Captures, Regex};
use std::sync::OnceLock;

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The other way round, for what comes from Slack: it sends these three so that
/// they do not pass for its own `<…>`. `&` last: `&amp;lt;` was typed as `&lt;`.
pub fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Whether a code block begins with this line. One with backticks further on
/// (```` ```npm install``` ````) has its code in itself: what stands behind the
/// marks is no name of a language then.
fn opens_block(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") && !t.trim_start_matches('`').contains('`')
}

pub fn to_mrkdwn(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if opens_block(line) {
            // Fenced code: content kept (escaped), the language tag dropped.
            out.push("```".into());
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                out.push(escape(lines[i]));
                i += 1;
            }
            out.push("```".into());
            i += 1;
            continue;
        }
        if is_table_row(line) && lines.get(i + 1).is_some_and(|l| is_separator(l)) {
            let start = i;
            i += 2;
            while i < lines.len() && is_table_row(lines[i]) {
                i += 1;
            }
            out.push(table(&lines[start..i]));
            continue;
        }
        out.push(convert_line(line));
        i += 1;
    }
    out.join("\n").trim_end().to_string()
}

fn is_table_row(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 2 && t.starts_with('|') && t.ends_with('|')
}

fn is_separator(line: &str) -> bool {
    is_table_row(line) && line.trim().chars().all(|c| matches!(c, '|' | ':' | '-' | ' ' | '\t'))
}

/// A Markdown table as one "*Header*: cell" block per row.
fn table(rows: &[&str]) -> String {
    let cells = |l: &str| l.trim().trim_matches('|').split('|').map(|c| c.trim().to_string()).collect::<Vec<_>>();
    let headers = cells(rows[0]);
    rows[2..]
        .iter()
        .map(|r| {
            let c = cells(r);
            headers
                .iter()
                .enumerate()
                .filter_map(|(i, h)| c.get(i).filter(|v| !v.is_empty()).map(|v| format!("*{}*: {}", inline(&strip_bold(h)), inline(v))))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|r| !r.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn strip_bold(s: &str) -> String {
    s.replace("**", "")
}

fn convert_line(line: &str) -> String {
    static HEADING: OnceLock<Regex> = OnceLock::new();
    static RULE: OnceLock<Regex> = OnceLock::new();
    static BULLET: OnceLock<Regex> = OnceLock::new();
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    if let Some(c) = re(&HEADING, r"^#{1,6}\s+(.+?)\s*#*\s*$").captures(trimmed) {
        return format!("*{}*", inline(&strip_bold(&c[1])));
    }
    if re(&RULE, r"^(?:(?:-\s*){3,}|(?:\*\s*){3,}|(?:_\s*){3,})$").is_match(trimmed) {
        return "──────────".into();
    }
    if let Some(c) = re(&BULLET, r"^[-*+]\s+(.*)$").captures(trimmed) {
        return format!("{indent}• {}", inline(&c[1]));
    }
    if let Some(rest) = trimmed.strip_prefix('>') {
        return format!("> {}", inline(rest.trim_start()));
    }
    format!("{indent}{}", inline(trimmed))
}

/// Inline formatting; `code spans` are kept as they are (escaped). One that
/// begins with several backticks ends with as many.
fn inline(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('`') {
        let run = rest[start..].chars().take_while(|c| *c == '`').count();
        let n = if rest[start + run..].contains(&rest[start..start + run]) { run } else { 1 };
        let Some(len) = rest[start + n..].find(&rest[start..start + n]) else { break };
        let end = start + n + len + n;
        out.push_str(&convert(&rest[..start]));
        out.push_str(&escape(&rest[start..end]));
        rest = &rest[end..];
    }
    out.push_str(&convert(rest));
    out
}

/// Placeholder for text that later rules must not touch.
fn hold(saved: &mut Vec<String>, text: String) -> String {
    saved.push(text);
    format!("\u{E000}{}\u{E001}", saved.len() - 1)
}

fn convert(s: &str) -> String {
    static LINK: OnceLock<Regex> = OnceLock::new();
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    static URL: OnceLock<Regex> = OnceLock::new();
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static BOLD_UNDERSCORE: OnceLock<Regex> = OnceLock::new();
    static ITALIC: OnceLock<Regex> = OnceLock::new();
    static STRIKE: OnceLock<Regex> = OnceLock::new();
    static HELD: OnceLock<Regex> = OnceLock::new();
    if s.is_empty() {
        return String::new();
    }
    let mut saved: Vec<String> = Vec::new();
    // [text](url) and ![alt](url) → <url|text>
    let s = re(&LINK, r#"!?\[([^\]]*)\]\(\s*<?([^()\s<>]+)>?(?:\s+"[^"]*")?\s*\)"#).replace_all(s, |c: &Captures| {
        let label = if c[1].trim().is_empty() { c[2].to_string() } else { escape(&strip_bold(&c[1])) };
        hold(&mut saved, format!("<{}|{label}>", &c[2]))
    });
    // Slack's own tokens (<@U1>, <#C1|x>, <!here>, <https://…>) stay as they are.
    let s = re(&TOKEN, r"<(?:[@#!]|https?://|mailto:)[^<>]*>").replace_all(&s, |c: &Captures| hold(&mut saved, c[0].to_string()));
    // Bare URLs are not escaped (Slack links them as written).
    let s = re(&URL, r"https?://[^\s<>]+").replace_all(&s, |c: &Captures| hold(&mut saved, c[0].to_string()));
    let s = escape(&s);
    let s = re(&BOLD, r"\*\*(.+?)\*\*").replace_all(&s, "\u{E002}$1\u{E002}");
    let s = re(&BOLD_UNDERSCORE, r"(^|[\s(])__([^_\s][^_]*?)__($|[\s).,;:!?])").replace_all(&s, "$1\u{E002}$2\u{E002}$3");
    let s = re(&ITALIC, r"\*([^*\s](?:[^*]*?[^*\s])?)\*").replace_all(&s, "_${1}_");
    let s = re(&STRIKE, r"~~(.+?)~~").replace_all(&s, "~$1~");
    let s = s.replace('\u{E002}', "*");
    re(&HELD, "\u{E000}(\\d+)\u{E001}")
        .replace_all(&s, |c: &Captures| c[1].parse::<usize>().ok().and_then(|i| saved.get(i).cloned()).unwrap_or_default())
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_formatting() {
        assert_eq!(to_mrkdwn("# Title"), "*Title*");
        assert_eq!(to_mrkdwn("## **Bold title** ##"), "*Bold title*");
        assert_eq!(to_mrkdwn("some **bold** and *italic* and ~~gone~~"), "some *bold* and _italic_ and ~gone~");
        assert_eq!(to_mrkdwn("__strong__ but snake_case_name and __init__x"), "*strong* but snake_case_name and __init__x");
        assert_eq!(to_mrkdwn("2 * 3 * 4"), "2 * 3 * 4");
        assert_eq!(to_mrkdwn("- one\n  * two\n+ three"), "• one\n  • two\n• three");
        assert_eq!(to_mrkdwn("> quoted **text**"), "> quoted *text*");
        assert_eq!(to_mrkdwn("---"), "──────────");
    }

    #[test]
    fn links_and_escaping() {
        assert_eq!(to_mrkdwn("see [the docs](https://x.io/a?b=1&c=2)"), "see <https://x.io/a?b=1&c=2|the docs>");
        assert_eq!(to_mrkdwn("![chart](https://x.io/c.png)"), "<https://x.io/c.png|chart>");
        assert_eq!(to_mrkdwn("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
        assert_eq!(to_mrkdwn("hi <@U123> in <#C1|general> <!here>"), "hi <@U123> in <#C1|general> <!here>");
        assert_eq!(to_mrkdwn("go to https://x.io/?a=1&b=2 now"), "go to https://x.io/?a=1&b=2 now");
        assert_eq!(to_mrkdwn("a_b https://x.io/some_path_here *it*"), "a_b https://x.io/some_path_here _it_");
    }

    #[test]
    fn what_slack_escapes_is_read_as_it_was_typed() {
        assert_eq!(unescape("if a &lt; b &amp;&amp; c &gt; d"), "if a < b && c > d");
        assert_eq!(unescape("see <https://x.io/?a=1&amp;b=2|the page>"), "see <https://x.io/?a=1&b=2|the page>");
        for typed in ["&lt;b&gt; &amp;amp; &nbsp; R&D", "<@U1> &", "plain, tiếng Việt"] {
            assert_eq!(unescape(&escape(typed)), typed);
        }
    }

    #[test]
    fn code_is_kept() {
        assert_eq!(to_mrkdwn("run `a **b** <c>` now"), "run `a **b** &lt;c&gt;` now");
        let fenced = "Intro\n```rust\nlet x = **y**;\nif a < b {}\n```\nDone **ok**";
        assert_eq!(to_mrkdwn(fenced), "Intro\n```\nlet x = **y**;\nif a &lt; b {}\n```\nDone *ok*");
    }

    /// The command was taken for the name of a language and left out, and the
    /// rest of the answer stood there as code.
    #[test]
    fn a_block_on_one_line_keeps_its_words() {
        assert_eq!(to_mrkdwn("Run this:\n```npm install```\nThen open the **page**."), "Run this:\n```npm install```\nThen open the *page*.");
        assert_eq!(to_mrkdwn("```npm i```\nor\n```npm **ci**``` as *you* like"), "```npm i```\nor\n```npm **ci**``` as _you_ like");
        assert_eq!(to_mrkdwn("- Use ```a < `b` *``` or ``c ` **d**`` **now**"), "• Use ```a &lt; `b` *``` or ``c ` **d**`` *now*");
        // Blocks on lines of their own, left open or in a list, are what they were.
        assert_eq!(to_mrkdwn("```sh\nnpm **i**\n```\n```npm ci```\n**ok**"), "```\nnpm **i**\n```\n```npm ci```\n*ok*");
        assert_eq!(to_mrkdwn("- one\n  ```sh\n  npm i\n  ```\n- two"), "• one\n```\n  npm i\n```\n• two");
        assert_eq!(to_mrkdwn("Now:\n```sh\nnpm **i**"), "Now:\n```\nnpm **i**\n```");
        assert_eq!(to_mrkdwn("three ``` marks and **bold**"), "three ``` marks and *bold*");
    }

    #[test]
    fn fenced_tables_stay_intact() {
        let text = "Intro\n\n```\n| a | b |\n| - | - |\n| 1 | 2 |\n```\n\nOutro";
        let out = to_mrkdwn(text);
        assert!(out.contains("```\n| a | b |\n| - | - |\n| 1 | 2 |\n```"), "{out}");
        assert!(!out.contains("*a*: 1"));
    }

    #[test]
    fn tables_become_lists() {
        let out = to_mrkdwn("| a | b |\n| - | - |\n| 1 | 2 |\n| 3 | 4 |");
        assert_eq!(out.lines().collect::<Vec<_>>(), vec!["*a*: 1", "*b*: 2", "", "*a*: 3", "*b*: 4"]);
    }
}
