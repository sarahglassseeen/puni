//! Text helpers shared by channel drivers.

/// Split `text` into pieces of at most `max` units (`utf16`: UTF-16 code
/// units as Telegram counts them; otherwise characters). Cuts at a blank
/// line, then a line break, then a space; a code fence left open at a cut
/// is closed and reopened in the next piece.
pub fn split_message(text: &str, max: usize, utf16: bool) -> Vec<String> {
    let unit = |c: char| if utf16 { c.len_utf16() } else { 1 };
    let max = max.max(16);
    let mut out = Vec::new();
    let mut rest: String = text.trim_end().to_string();
    let mut reopen: Option<String> = None;
    while !rest.is_empty() {
        let mut body = String::new();
        if let Some(fence) = reopen.take() {
            body.push_str(&fence);
            body.push('\n');
        }
        let budget = max.saturating_sub(body.chars().map(unit).sum::<usize>() + 4);
        let total: usize = rest.chars().map(unit).sum();
        if total <= budget {
            body.push_str(&rest);
            out.push(body);
            break;
        }
        // Byte index where `budget` units end.
        let mut used = 0;
        let mut end = rest.len();
        for (i, c) in rest.char_indices() {
            if used + unit(c) > budget {
                end = i;
                break;
            }
            used += unit(c);
        }
        let head = &rest[..end];
        let min = end / 3;
        let cut = head
            .rfind("\n\n")
            .filter(|&i| i > min)
            .or_else(|| head.rfind('\n').filter(|&i| i > min))
            .or_else(|| head.rfind(' ').filter(|&i| i > min))
            .unwrap_or(end);
        let cut = if cut == 0 { end.max(rest.chars().next().map(char::len_utf8).unwrap_or(1)) } else { cut };
        let piece = rest[..cut].trim_end().to_string();
        rest = rest[cut..].trim_start_matches(['\n', ' ']).to_string();
        // Keep code blocks balanced across pieces.
        body.push_str(&piece);
        let fences: Vec<String> = body.lines().filter(|l| l.trim_start().starts_with("```")).map(|l| l.trim().to_string()).collect();
        if fences.len() % 2 == 1 {
            let opener = fences.last().cloned().unwrap_or_else(|| "```".into());
            body.push_str("\n```");
            reopen = Some(opener);
        }
        out.push(body);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Escape `&`, `<`, `>` for HTML-formatted messages.
pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_one_piece() {
        assert_eq!(split_message("hello", 100, false), vec!["hello".to_string()]);
    }

    #[test]
    fn splits_at_paragraphs_and_respects_the_limit() {
        let para = "word ".repeat(30);
        let text = format!("{para}\n\n{para}\n\n{para}");
        let parts = split_message(&text, 200, false);
        assert!(parts.len() >= 2);
        for p in &parts {
            assert!(p.chars().count() <= 200, "{}", p.len());
        }
        assert_eq!(parts.join(" ").split_whitespace().count(), 90);
    }

    #[test]
    fn utf16_counts_emoji_as_two() {
        let text = "😀".repeat(60);
        let parts = split_message(&text, 50, true);
        for p in &parts {
            assert!(p.encode_utf16().count() <= 50);
        }
        assert_eq!(parts.concat().chars().count(), 60);
    }

    #[test]
    fn code_fences_are_reopened() {
        let code = (0..60).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let text = format!("Intro\n```rust\n{code}\n```\nDone");
        let parts = split_message(&text, 200, false);
        assert!(parts.len() > 1);
        for p in &parts {
            assert_eq!(p.matches("```").count() % 2, 0, "{p}");
        }
        assert!(parts[1].starts_with("```rust"));
    }
}
