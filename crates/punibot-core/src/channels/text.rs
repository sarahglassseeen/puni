//! Text helpers shared by channel drivers.

use crate::commands::CHANNEL_COMMANDS;

/// Split `text` into pieces of at most `max` units (`utf16`: UTF-16 code
/// units as Telegram counts them; otherwise characters). Cuts at a blank
/// line, then a line break, then a space (or behind a Chinese sentence); a code
/// fence left open at a cut is closed and reopened in the next piece ([`open_fence`]).
pub fn split_message(text: &str, max: usize, utf16: bool) -> Vec<String> {
    let unit = |c: char| if utf16 { c.len_utf16() } else { 1 };
    let max = max.max(16);
    // What closing a block at a cut may take.
    let close = 1 + if text.contains("````") { LONGEST_FENCE } else { 3 };
    let mut out = Vec::new();
    let mut rest: String = text.trim_end().to_string();
    let mut reopen: Option<String> = None;
    while !rest.is_empty() {
        let mut body = String::new();
        if let Some(fence) = reopen.take() {
            body.push_str(&fence);
            body.push('\n');
        }
        // (Whatever is said again: each piece brings something new, or there would
        // be no end to them.)
        let budget = max.saturating_sub(body.chars().map(unit).sum::<usize>() + close).max(max / 2);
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
            // (Chinese has no blanks between its words: there a sentence has to end.)
            .or_else(|| head.rfind([' ', '。', '！', '？', '；']).map(|i| i + if head[i..].starts_with(' ') { 0 } else { '。'.len_utf8() }).filter(|&i| i > min))
            .unwrap_or(end);
        let cut = if cut == 0 { end.max(rest.chars().next().map(char::len_utf8).unwrap_or(1)) } else { cut };
        body.push_str(&rest[..cut]);
        // Keep code blocks balanced across pieces.
        let open = open_before(&body, Some(&rest[cut..]));
        rest.drain(..cut + gap(&rest[cut..], open.is_some()));
        match open {
            Some((closing, again)) => {
                body.push_str(&closing);
                reopen = Some(again);
            }
            None => body.truncate(body.trim_end().len()),
        }
        out.push(body);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// More backticks than this in a row are no fence.
const LONGEST_FENCE: usize = 8;

/// The code block that is still open where `text` ends: what closes it there, and
/// the line that opens it again behind the cut. That is the fence and the name of
/// the language, never code: some models begin that on the line of the fence.
pub fn open_fence(text: &str) -> Option<(String, String)> {
    open_before(text, None)
}

/// The same. `rest`: what comes behind `text`, where all of it is known.
fn open_before(text: &str, rest: Option<&str>) -> Option<(String, String)> {
    // The fence, what stands behind it, and whether its line is the last one.
    let mut open: Option<(&str, &str, bool)> = None;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let (fence, behind) = fence_of(line);
        open = match open {
            // (A line "```npm install```" opens nothing.)
            None => ((3..=LONGEST_FENCE).contains(&fence.len()) && !behind.contains('`')).then_some((fence, behind, true)),
            // It ends with a fence of its own, or with one behind the last of the code.
            Some((f, _, _)) if fence.len() >= f.len() && ends(behind) => None,
            // A README in a block has blocks of its own, mostly with the same fence.
            // They are counted in pairs, as most programs show them: behind the last
            // end nothing is open. But when that end is missing, whatever follows would
            // be taken for code: then the next end is that of the first block.
            Some((f, _, _)) if fence.len() >= f.len() && !behind.contains('`') && rest.is_none_or(|r| ends_behind(f, lines.clone().chain(r.lines()))) => None,
            Some((f, _, _)) if fence.is_empty() && line.trim_end().ends_with(f) => None,
            Some((f, said, _)) => Some((f, said, false)),
        };
    }
    let (fence, behind, last) = open?;
    if is_language(behind) {
        return Some((format!("\n{fence}"), format!("{fence}{}", behind.trim())));
    }
    // (Closed in the same line, code there stays code. With its fence on a line of
    // its own it would pass for the name of the language, which nobody is shown.)
    Some((if last { fence.to_string() } else { format!("\n{fence}") }, fence.to_string()))
}

/// Whether this can be the name of a language (or none).
fn is_language(behind: &str) -> bool {
    let word = behind.trim();
    word.len() <= 20 && word.chars().all(|c| c.is_ascii_alphanumeric() || "+-_#.".contains(c))
}

/// Whether a fence with this behind it ends a block: nothing, or the next sentence,
/// which some models write on the same line. A name begins a block, and what has
/// backticks itself is code within the line.
fn ends(behind: &str) -> bool {
    !behind.starts_with(char::is_alphanumeric) || !is_language(behind) && !behind.contains('`')
}

/// The backticks a line begins with, and what stands behind them.
fn fence_of(line: &str) -> (&str, &str) {
    let line = line.trim();
    line.split_at(line.len() - line.trim_start_matches('`').len())
}

/// Whether both blocks end in `lines`: the one `fence` has opened, and one in it that
/// has just begun.
fn ends_behind<'a>(fence: &str, lines: impl Iterator<Item = &'a str>) -> bool {
    let mut deep = 2;
    for (_, behind) in lines.map(fence_of).filter(|(f, behind)| f.len() >= fence.len() && !behind.contains('`')) {
        deep += if ends(behind) { -1 } else { 1 };
        if deep == 0 {
            return true;
        }
    }
    false
}

/// How much of what stands behind a cut goes with it, since a new message begins
/// there: in code only the end of the line, for blanks mean something in it.
pub fn gap(rest: &str, in_code: bool) -> usize {
    if in_code { usize::from(rest.starts_with('\n')) } else { rest.len() - rest.trim_start_matches(['\n', ' ']).len() }
}

/// The command of a chat channel these words begin with (`/stop@my_bot` too), and
/// what stands behind it.
fn command_in(words: &str) -> Option<(String, &str)> {
    let words = words.trim();
    let (head, rest) = words.split_once(char::is_whitespace).unwrap_or((words, ""));
    let name = head.split('@').next().unwrap_or(head).to_ascii_lowercase();
    let known = CHANNEL_COMMANDS.iter().any(|(c, _)| *c == name) || matches!(name.as_str(), "/start" | "/reset" | "/pairing");
    known.then(|| (name, rest.trim()))
}

/// Whether these words are a command that needs nothing beside it: all do but a
/// task (`/goal <task>`).
pub fn is_bare_command(words: &str) -> bool {
    command_in(words).is_some_and(|(name, rest)| name != "/goal" || rest.is_empty())
}

/// What somebody has written, with the message he answers (`quote`) in front of it.
/// A command is one only at the beginning: `/stop` goes alone, and what a task is
/// about stands behind it.
pub fn with_quote(quote: &str, words: &str) -> String {
    if is_bare_command(words) {
        words.to_string()
    } else if words.trim().is_empty() {
        quote.to_string()
    } else if command_in(words).is_some() {
        format!("{words}\n{quote}")
    } else {
        format!("{quote}\n{words}")
    }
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

    /// Chinese has no blanks: it is cut behind a sentence, not in a word.
    #[test]
    fn chinese_is_cut_behind_a_sentence() {
        for (sentence, max) in [("你好，世界。", 100), ("真的吗？", 50)] {
            let text = sentence.repeat(60);
            let parts = split_message(&text, max, false);
            assert!(parts.len() > 2 && parts.iter().all(|p| p.ends_with(['。', '？']) && p.chars().count() <= max), "{parts:?}");
            assert_eq!(parts.concat(), text);
        }
        // A blank or a new line behind the last sentence counts as before.
        assert_eq!(split_message("好。\nmột hai ba bốn năm sáu", 20, false), ["好。\nmột hai ba", "bốn năm sáu"]);
    }

    /// `/stop` written as an answer to a message is a command all the same.
    #[test]
    fn a_quote_stands_where_a_command_stays_one() {
        let quote = "[Reply to: xoá thư mục cũ]";
        for (words, sent) in [
            ("/stop", "/stop"),
            (" /NEW\n", " /NEW\n"),
            ("/stop@my_bot", "/stop@my_bot"),
            ("/cancel_goal", "/cancel_goal"),
            ("/pairing approve ABCD", "/pairing approve ABCD"),
            ("/goal", "/goal"),
            ("/goal làm việc này", "/goal làm việc này\n[Reply to: xoá thư mục cũ]"),
            // No commands.
            ("làm đi", "[Reply to: xoá thư mục cũ]\nlàm đi"),
            ("/etc/hosts là gì?", "[Reply to: xoá thư mục cũ]\n/etc/hosts là gì?"),
            ("/stopwatch", "[Reply to: xoá thư mục cũ]\n/stopwatch"),
            ("gõ /stop được không?", "[Reply to: xoá thư mục cũ]\ngõ /stop được không?"),
            ("", quote),
        ] {
            assert_eq!(with_quote(quote, words), sent, "{words:?}");
        }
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
        // Code within a line opens no block.
        let text = format!("```npm install```\n{code}");
        assert_eq!(split_message(&text, 200, false).iter().map(|p| p.matches("```").count()).sum::<usize>(), 2);
    }

    /// Code on the line of the fence came again in every piece, with one new letter
    /// each: thousands of messages.
    #[test]
    fn code_beside_the_fence_comes_once() {
        let words = "abcd ".repeat(880);
        let solid = "x".repeat(7_000);
        for (text, max, pieces, first, again) in [
            (format!("```{}```", words.trim()), 2_000, 3, "```abcd ", "```\n abcd "),
            (format!("```{solid}"), 4_000, 2, "```xxx", "```\nxxx"),
            (format!("```{solid}```\nxong"), 4_000, 2, "```xxx", "```\nxxx"),
            (format!("```json {{{words}}}\n```\nxong"), 4_000, 2, "```json {abcd", "```\n abcd "),
        ] {
            let parts = split_message(&text, max, true);
            assert_eq!(parts.len(), pieces, "{}", &text[..20]);
            assert!(parts[0].starts_with(first) && parts[0].ends_with("```") && !parts[0].ends_with("\n```"), "{}", &text[..20]);
            assert!(parts[1..].iter().all(|p| p.starts_with(again)), "{}", &text[..20]);
            assert!(parts.iter().all(|p| p.chars().count() <= max), "{}", &text[..20]);
            let code = |s: &str| s.chars().filter(|c| "abcdx".contains(*c)).count();
            assert_eq!(parts.iter().map(|p| code(p)).sum::<usize>(), code(&text), "nothing is lost, nothing comes twice");
        }
        // What follows such a block is no code.
        let parts = split_message(&format!("```{words}```\n{}", "Câu này là lời. ".repeat(200)), 2_000, true);
        assert!(parts.len() == 4 && parts[2].starts_with("```\n abcd ") && parts[2].matches("```").count() == 2 && !parts[3].contains('`'), "{parts:?}");
    }

    /// What follows a README with blocks of its own is no code, nor what follows a
    /// block whose end was forgotten.
    #[test]
    fn blocks_in_a_block() {
        let words = "Lưu ý: **đổi mật khẩu** trước khi chạy.\n".repeat(160);
        let usage = "Cách dùng ở đây.\n".repeat(140);
        for (code, pieces) in [
            ("```markdown\n# Kho\n\n```bash\nnpm install\n```\n\nXong.\n```".to_string(), 4),
            ("```\n# Kho\n```bash\nnpm i\n```\nrồi\n```bash\nnpm t\n```\n```".into(), 4),
            ("```python\ndef f():\n    \"\"\"\n    ```bash\n    f 1\n    ```\n    \"\"\"\n```".into(), 4),
            // Cut behind the block in it, and in that one.
            (format!("```markdown\n# Kho\n\n```bash\nnpm install\n```\n\n{usage}```"), 5),
            (format!("```markdown\n# Kho\n```bash\n{}```\nXong.\n```", "npm install\n".repeat(200)), 5),
            // An end is missing: that of the first block, and that of the README.
            ("```sh\nls\n\nRồi:\n```py\nprint(1)\n```".into(), 4),
            ("```markdown\n# Kho\n```bash\nnpm i\n```".into(), 4),
        ] {
            let parts = split_message(&format!("Đây là README:\n\n{code}\n\n{words}"), 2_000, false);
            assert_eq!(parts.len(), pieces, "{code}");
            let first = parts.iter().position(|p| p.contains("Lưu ý")).unwrap();
            assert!(parts[first].ends_with("chạy.") && parts[first + 1..].iter().all(|p| !p.contains('`')), "{code}: {parts:?}");
        }
        // The README itself stays code behind a cut, and what a block names stays its language.
        let parts = split_message(&format!("```markdown\n# Kho\n\n```bash\nnpm install\n```\n\n{usage}```\n\n{words}"), 2_000, false);
        assert!(parts[0].ends_with("\n```") && parts[1].starts_with("```\nCách dùng"), "{parts:?}");
        let parts = split_message(&format!("```sh\n{}```\n```py\n{}```", "ls\n".repeat(150), "x = 1\n".repeat(100)), 400, false);
        assert!(parts[1].starts_with("```sh\nls") && parts.last().unwrap().starts_with("```py\nx"), "{parts:?}");
    }

    /// A line of code keeps its place when a message begins with it.
    #[test]
    fn code_keeps_its_blanks_at_a_cut() {
        let code: String = std::iter::once("def f():\n".to_string()).chain((0..60).map(|i| format!("    x{i} = {i}\n{}", if i % 7 == 0 { "\n" } else { "" }))).collect();
        let parts = split_message(&format!("```python\n{code}```"), 300, false);
        assert_eq!(parts.len(), 3);
        let lines: Vec<&str> = parts.iter().flat_map(|p| p.strip_prefix("```python\n").unwrap().strip_suffix("\n```").unwrap().split('\n')).collect();
        assert_eq!(lines.join("\n") + "\n", code);
        // Between words nothing is left at the edges, as before.
        let parts = split_message(&"Một câu dài. \n\n".repeat(40), 100, false);
        assert!(parts.iter().all(|p| p.trim() == p), "{parts:?}");
    }

    #[test]
    fn a_block_that_is_open() {
        let open = |text: &str| open_fence(text).map(|(close, again)| format!("{close}|{again}")).unwrap_or_default();
        for (text, is) in [
            ("```python\nx = 1", "\n```|```python"),
            ("- một\n  ``` c++\n  int x;", "\n```|```c++"),
            ("```\nx", "\n```|```"),
            ("````md\n```py\nx\n```\ny", "\n````|````md"),
            // Code, not the name of a language.
            ("```npm install", "```|```"),
            ("```npm install\nnpm start", "\n```|```"),
            ("```{\"a\":1}", "```|```"),
            // Blocks in a block are counted in pairs.
            ("```markdown\n# Kho\n```bash\nls\n```\nXong.", "\n```|```"),
            ("```markdown\n# Kho\n```bash\nls\n```\nXong.\n```\nlời", ""),
            ("```sh\nls\n```npm start```\nx", "\n```|```sh"),
            // Nothing is open.
            ("```sh\nls\n```\nxong", ""),
            ("```sh\nls -la```\nxong", ""),
            ("```sh\nls\n```, xong", ""),
            ("```sh\nls\n```Giải thích:\nxong", ""),
            ("```markdown\n```sh\nls\n```Giải thích:\nXong.", "\n```|```"),
            ("```npm install```\nxong", ""),
            ("gõ ``` rồi xuống dòng", ""),
            ("`````````\nx", ""),
            ("", ""),
        ] {
            assert_eq!(open(text), is, "{text:?}");
        }
    }
}
