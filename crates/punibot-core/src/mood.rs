//! What the mascot feels, decided by the model that answers.
//!
//! While the mascot is on screen ([`set_active`]), the system prompt of local
//! chats asks the model to put `[mood: happy]` (or `[mood: happy, wave]`) into
//! its reply where it feels that way. [`Filter`] takes these tags out of the
//! streamed text, so they are never shown, said or stored, and the turn
//! publishes them as `mood` events at their place between the `delta`s.
//! `[wait]` (asked for in [`crate::tts::voice_note`]) means "the user was not
//! done talking": it becomes a `voice_wait` event. `[bye]` (also from the
//! voice note) means "the user said goodbye": the spoken conversation ends once
//! this reply has been said, a `voice_bye` event. `[speak]`
//! ([`crate::tts::voice_prompt`]) means "read this reply aloud": a `speak` event.
//!
//! The same characters are ordinary text elsewhere (`useMemo(…, [wait])`), so a
//! tag counts only where it can be one: never in code, and `[speak]`, `[wait]`
//! and `[bye]` only at the place the model is asked to put them.

use std::sync::atomic::{AtomicBool, Ordering};

/// The names the mascot knows (`punibot_mascot::Mood`, `Move`; a test in the app compares them).
pub const MOODS: [&str; 14] = ["calm", "happy", "wink", "love", "shy", "proud", "pout", "angry", "sad", "surprised", "excited", "thinking", "sleepy", "dizzy"];
pub const MOVES: [&str; 8] = ["wave", "point", "heart", "think", "cheer", "shy", "hips", "dance"];

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// The app says whether the mascot is on screen.
pub fn set_active(on: bool) {
    ACTIVE.store(on, Ordering::Relaxed);
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// The part of the system prompt that gives the model its face.
pub fn prompt() -> String {
    format!(
        "# Your face\n\n\
         You have a body on the user's screen: an animated fox girl, and you alone decide what she feels. \
         Begin every reply with one tag, `[mood: NAME]`, for what you feel about this message right now: {}.\n\
         - Add another tag further on only where the feeling changes, at most three in one reply.\n\
         - A gesture may go with it, `[mood: happy, wave]`: {}.\n\
         - Be honest and varied, like a person: `wink` when you joke, `shy` when you are praised, `proud` after solving something hard, \
         `sad` when the user is hurt or you made a mistake, `thinking` for a hard question, `calm` for plain facts. \
         Never a cheerful face for bad news; `dance` only to celebrate.\n\
         - The tags are taken out before the user reads or hears the reply. Never mention or explain them.",
        MOODS.join(", "),
        MOVES.join(", ")
    )
}

/// Goes with the newest message only (never stored): earlier replies reach the
/// model without their tags, and it would take that for the custom.
const REMINDER: &str = "\n\n[Your face: begin the reply with [mood: NAME] or [mood: NAME, GESTURE].]";

/// Adds the reminder to a user message on its way to the model.
pub fn remind(message: &mut serde_json::Value) {
    match message.get_mut("content") {
        Some(serde_json::Value::String(s)) => s.push_str(REMINDER),
        Some(serde_json::Value::Array(parts)) => parts.push(serde_json::json!({ "type": "text", "text": REMINDER.trim_start() })),
        _ => {}
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cue {
    Mood { mood: String, gesture: Option<String> },
    /// The user was cut off: keep listening.
    Wait,
    /// Read this reply aloud, though the message was typed.
    Speak,
    /// The user said goodbye: end the spoken conversation after this reply.
    Bye,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Text(String),
    Cue(Cue),
}

const MOOD_TAG: &str = "[mood:";
const PLAIN_TAGS: [(&str, Cue); 3] = [("[wait]", Cue::Wait), ("[speak]", Cue::Speak), ("[bye]", Cue::Bye)];
/// A tag is never longer than this.
const TAG_MAX: usize = 48;

/// Takes the tags out of text that arrives in pieces; the beginning of a
/// possible tag is held back until it is clear what it is. However the text is
/// cut, the same comes out.
#[derive(Debug, Default)]
pub struct Filter {
    held: String,
    /// A tag was just taken out: spaces after it go too, and where it stood alone
    /// on its line that line. Behind words the line has to end: a block of code or
    /// a list may begin on the next one.
    skip_space: bool,
    place: Place,
}

/// Where in the markdown the text has come.
#[derive(Debug, Default)]
struct Place {
    /// There were words already.
    begun: bool,
    /// The character in front; none at the beginning and right behind a tag.
    before: Option<char>,
    /// The line has more than the marks of quotes and list items by now.
    in_line: bool,
    /// The line stands in a quote.
    quoted: bool,
    /// What may become the mark of a list item (`-`, `12.`).
    mark: String,
    /// The open block of code: its character, how many of them, and whether it
    /// stands in a quote.
    fence: Option<(char, usize, bool)>,
    /// This line has opened it.
    opens: bool,
    /// This line closes it, unless something follows.
    closes: bool,
    /// How many backticks have begun code within the paragraph (0: none).
    ticks: usize,
}

impl Place {
    /// A character goes by, or `n` backticks or tildes in a row.
    fn pass(&mut self, c: char, n: usize) {
        let before = self.before.replace(c);
        if c == '\n' {
            let left = |f: (char, usize, bool)| f.2 && !self.quoted;
            if self.closes || self.fence.is_some_and(left) {
                self.fence = None;
            }
            // An empty line ends the paragraph, and code that was never closed.
            if !self.in_line {
                self.ticks = 0;
            }
            (self.in_line, self.quoted, self.opens, self.closes) = (false, false, false, false);
            self.mark.clear();
            return;
        }
        if c.is_whitespace() {
            if !self.in_line && !self.mark.is_empty() {
                let digits = self.mark.trim_end_matches(['.', ')']);
                let item = matches!(self.mark.as_str(), "-" | "*" | "+") || digits.len() + 1 == self.mark.len() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
                self.mark.clear();
                // A new item is a new paragraph.
                if item {
                    self.ticks = 0;
                } else {
                    self.in_line = true;
                }
            }
            return;
        }
        self.begun = true;
        if !self.in_line && c == '>' && self.mark.is_empty() && self.fence.is_none_or(|f| f.2) {
            self.quoted = true;
            return;
        }
        if let Some((mark, len, in_quote)) = self.fence {
            if in_quote && !self.quoted {
                // The quote has ended, and its block with it.
                self.fence = None;
            } else if self.opens && mark == '`' && c == '`' {
                // "```x```" is code within the line.
                (self.fence, self.opens, self.ticks) = (None, false, len);
            } else {
                let first = !std::mem::replace(&mut self.in_line, true);
                self.closes = first && c == mark && n >= len;
                return;
            }
        }
        if !self.in_line {
            if matches!(c, '-' | '*' | '+' | '.' | ')' | '0'..='9') && self.mark.len() < 10 {
                self.mark.push(c);
                return;
            }
            self.in_line = true;
            // A heading or a table begins a new paragraph.
            if matches!(c, '#' | '|') {
                self.ticks = 0;
            }
            if n >= 3 && self.mark.is_empty() {
                (self.fence, self.opens, self.ticks) = (Some((c, n, self.quoted)), true, 0);
                return;
            }
        }
        if c == '`' {
            // (`\`` is a character like any other, but not within code.)
            let n = if self.ticks == 0 && before == Some('\\') { n - 1 } else { n };
            self.ticks = match self.ticks {
                0 => n,
                open if open == n => 0,
                open => open,
            };
        }
    }

    /// `delays[wait]`, `f()[wait]`: what follows is an index.
    fn before_index(&self) -> bool {
        self.before.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ')' | ']' | '}' | '"' | '\'' | '\\'))
    }

    /// "[bye] Tạm biệt nhé!": models put it in front of a sentence, too. (Not
    /// "[bye] là gì?", which speaks of it.)
    fn leads(&self, behind: &str, last: bool) -> Result<bool, ()> {
        match behind.trim_start().chars().next().filter(|_| !self.begun) {
            Some(c) => Ok(c.is_uppercase()),
            None => if self.begun || last { Ok(false) } else { Err(()) },
        }
    }

    /// The tag `rest` begins with, if it counts here. `Err`: cannot tell yet.
    fn tag(&self, rest: &str, last: bool) -> Result<Option<(Option<Cue>, usize)>, ()> {
        if self.fence.is_some() {
            return Ok(None);
        }
        let found = match tag_at(rest) {
            Err(()) if last => None,
            found => found?,
        };
        let Some((cue, end)) = found else { return Ok(None) };
        let behind = &rest[end..];
        let counts = match &cue {
            // In front of the answer. (`[speak](…)` is a link.)
            Some(Cue::Speak) if self.begun => false,
            Some(Cue::Speak) if behind.is_empty() && !last => return Err(()),
            Some(Cue::Speak) => !behind.starts_with(['(', ':']),
            // At its end, or all there is. (Code within a line is no question
            // here: its closing backtick would follow.)
            Some(Cue::Wait | Cue::Bye) => !self.before_index() && (self.leads(behind, last)? || ends_here(behind, last)?),
            _ => self.ticks == 0,
        };
        Ok(counts.then_some((cue, end)))
    }
}

/// Whether nothing follows but other tags, a full stop or an emoji. `Err`:
/// cannot tell yet.
fn ends_here(behind: &str, last: bool) -> Result<bool, ()> {
    let mut rest = behind.trim_start();
    while let Some(c) = rest.chars().next() {
        // (Not a closing quote: “[bye]”.)
        if matches!(c, '.' | '!') || !c.is_ascii() && !c.is_alphanumeric() && !matches!(c, '”' | '’' | '»') {
            rest = rest[c.len_utf8()..].trim_start();
            continue;
        }
        match tag_at(rest) {
            Ok(Some((cue, end))) if cue != Some(Cue::Speak) => rest = rest[end..].trim_start(),
            Err(()) if !last => return Err(()),
            _ => return Ok(false),
        }
    }
    if last { Ok(true) } else { Err(()) }
}

/// `Ok(Some((cue, end)))`: a whole tag at the start of `s`; `Ok(None)`: not a tag; `Err`: cannot tell yet.
fn tag_at(s: &str) -> Result<Option<(Option<Cue>, usize)>, ()> {
    let low = s.chars().take(TAG_MAX + 1).collect::<String>().to_ascii_lowercase();
    for (tag, cue) in PLAIN_TAGS {
        if low.starts_with(tag) {
            return Ok(Some((Some(cue), tag.len())));
        }
    }
    if PLAIN_TAGS.iter().any(|(t, _)| t.starts_with(&low)) || MOOD_TAG.starts_with(&low) {
        return Err(());
    }
    if !low.starts_with(MOOD_TAG) {
        return Ok(None);
    }
    match low.find(']') {
        Some(end) if end <= TAG_MAX => {
            let mut names = low[MOOD_TAG.len()..end].split([',', '+', '/', ' ', ';']).map(str::trim).filter(|w| !w.is_empty());
            let cue = names.next().map(|first| match names.next() {
                // "happy, wink": two moods, the second is the finer one.
                Some(second) if !MOVES.contains(&second) && MOODS.contains(&second) => Cue::Mood { mood: second.to_string(), gesture: None },
                second => Cue::Mood { mood: first.to_string(), gesture: second.map(str::to_string) },
            });
            Ok(Some((cue, end + 1)))
        }
        None if low.len() <= TAG_MAX && !low.contains('\n') => Err(()),
        _ => Ok(None),
    }
}

impl Filter {
    pub fn push(&mut self, text: &str) -> Vec<Piece> {
        self.held.push_str(text);
        self.run(false)
    }

    /// The end of the text: what was held back is text after all.
    pub fn finish(&mut self) -> Vec<Piece> {
        self.run(true)
    }

    fn run(&mut self, last: bool) -> Vec<Piece> {
        let mut out = Vec::new();
        let mut text = String::new();
        let held = std::mem::take(&mut self.held);
        let mut at = 0;
        while let Some(c) = held[at..].chars().next() {
            let rest = &held[at..];
            if self.skip_space {
                if matches!(c, ' ' | '\t') || matches!(c, '\n' | '\r') && !self.place.in_line {
                    at += 1;
                    continue;
                }
                self.skip_space = false;
            }
            let mut n = 1;
            if matches!(c, '`' | '~') {
                n = rest.len() - rest.trim_start_matches(c).len();
                // What a run means goes by its length.
                if n == rest.len() && !last {
                    break;
                }
            } else if c == '[' {
                match self.place.tag(rest, last) {
                    Ok(Some((cue, end))) => {
                        if !text.is_empty() {
                            out.push(Piece::Text(std::mem::take(&mut text)));
                        }
                        out.extend(cue.map(Piece::Cue));
                        at += end;
                        self.skip_space = true;
                        self.place.before = None;
                        continue;
                    }
                    Ok(None) => {}
                    Err(()) => break,
                }
            }
            self.place.pass(c, n);
            let end = at + n * c.len_utf8();
            text.push_str(&held[at..end]);
            at = end;
        }
        self.held = held[at..].to_string();
        if !text.is_empty() {
            out.push(Piece::Text(text));
        }
        out
    }
}

/// Whether a reply is more than a face: it has words, or a sign that stands for
/// them (`[wait]`, `[bye]`), where the model was asked for one (`signs`).
pub fn says_something(text: &str, signs: bool) -> bool {
    let (words, cues) = strip(text);
    !words.trim().is_empty() || signs && cues.iter().any(|c| matches!(c, Cue::Wait | Cue::Bye))
}

/// A whole text without its tags, and the tags.
pub fn strip(text: &str) -> (String, Vec<Cue>) {
    let mut f = Filter::default();
    let (mut clean, mut cues) = (String::new(), Vec::new());
    for p in f.push(text).into_iter().chain(f.finish()) {
        match p {
            Piece::Text(t) => clean.push_str(&t),
            Piece::Cue(c) => cues.push(c),
        }
    }
    (if cues.is_empty() { clean } else { clean.trim_end().to_string() }, cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mood(m: &str, g: Option<&str>) -> Cue {
        Cue::Mood { mood: m.into(), gesture: g.map(str::to_string) }
    }

    /// The words and the tags of `text` when it comes in pieces of `size` characters.
    fn streamed(text: &str, size: usize) -> (String, Vec<Cue>) {
        let mut f = Filter::default();
        let mut pieces = Vec::new();
        for c in text.chars().collect::<Vec<_>>().chunks(size) {
            pieces.extend(f.push(&c.iter().collect::<String>()));
        }
        pieces.extend(f.finish());
        let (mut got, mut seen) = (String::new(), Vec::new());
        for p in pieces {
            match p {
                Piece::Text(t) => got.push_str(&t),
                Piece::Cue(c) => seen.push(c),
            }
        }
        (got, seen)
    }

    /// What comes out of `text`, whole and in pieces.
    #[track_caller]
    fn gives(text: &str, want: &str, cues: &[Cue]) {
        assert_eq!(strip(text), (want.to_string(), cues.to_vec()), "{text:?}");
        for size in 1..9 {
            let (got, seen) = streamed(text, size);
            let got = if seen.is_empty() { got.as_str() } else { got.trim_end() };
            assert_eq!((got, seen.as_slice()), (want, cues), "{text:?} in pieces of {size}");
        }
    }

    #[test]
    fn tags_are_taken_out_wherever_the_stream_is_cut() {
        let text = "[mood: happy, wave] Chào bạn! [laughs] Xem [tài liệu](http://a.b) và `[x]`.\n\n[Mood: wink]\nCòn gì nữa không? [mood:love]";
        let want = "Chào bạn! [laughs] Xem [tài liệu](http://a.b) và `[x]`.\n\nCòn gì nữa không?";
        gives(text, want, &[mood("happy", Some("wave")), mood("wink", None), mood("love", None)]);
    }

    #[test]
    fn in_code_nothing_is_a_tag() {
        for keep in [
            "```js\nconst d = useMemo(() => debounce(fn, wait), [wait]);\n```",
            "Đây là hook:\n\n```js\nuseEffect(run, [wait])\n```\n\nDùng `[bye]` hay `` a ` [mood: happy] `` đều được.",
            "Gõ `[bye]`",
            "[wait](https://a.b) và [bye][1]",
            "[speak](https://a.b)",
            "Thời gian là delays[wait]",
            "auto f = [wait] { return 1; };",
            "Lệnh [speak] và [wait] là gì?",
            "1. ```\n   [mood: sad]\n   ```\n2. xong",
            "> ```\n> [mood: sad]\n> ```",
            "~~~\n```\n[mood: sad]\n~~~",
            "````\n```\n[mood: sad]\n```\n````",
            "```\n> ```\n[mood: sad]\n```",
            "```\nchưa đóng [bye]",
            "```[mood: sad]``` trong dòng",
            "`hai dòng\n[mood: sad]`",
        ] {
            gives(keep, keep, &[]);
        }
    }

    #[test]
    fn behind_code_tags_count_again() {
        let sad = [mood("sad", None)];
        for (text, want) in [
            ("```js\nf([wait]);\n```\n[mood: sad] Xong.", "```js\nf([wait]);\n```\nXong."),
            ("```a``` rồi [mood: sad] xong", "```a``` rồi xong"),
            ("`a` rồi [mood: sad] xong", "`a` rồi xong"),
            ("1. Mở (Ctrl+`)\n2. Chạy [mood: sad] nhé", "1. Mở (Ctrl+`)\n2. Chạy nhé"),
            ("Nhấn ` nhé.\n\n[mood: sad] Xong", "Nhấn ` nhé.\n\nXong"),
            ("Dấu \\` thôi. [mood: sad] Xong", "Dấu \\` thôi. Xong"),
            ("> ```\n> a\n\nNgoài [mood: sad] đây", "> ```\n> a\n\nNgoài đây"),
            ("~~cũ~~ [mood: sad] mới", "~~cũ~~ mới"),
        ] {
            gives(text, want, &sad);
        }
        gives("```js\nf([wait]);\n```\n\nTạm biệt nhé! [bye]", "```js\nf([wait]);\n```\n\nTạm biệt nhé!", &[Cue::Bye]);
        gives("Phím Ctrl+` nhé. Tạm biệt! [bye]", "Phím Ctrl+` nhé. Tạm biệt!", &[Cue::Bye]);
    }

    /// A tag at the end of a line leaves the line its end: what begins on the next
    /// one is seen as what it is, by the filter and in the chat.
    #[test]
    fn a_tag_behind_words_leaves_the_line_its_end() {
        let (happy, proud, wink) = (mood("happy", None), mood("proud", None), mood("wink", None));
        let code = "```python\nprint(1) # [mood: sad]\n```";
        gives(
            &format!("[mood: happy] Mình viết xong hàm rồi! [mood: proud]\n\n{code}\n\nChạy thử nhé. [mood: wink] Có lỗi thì báo mình."),
            &format!("Mình viết xong hàm rồi! \n\n{code}\n\nChạy thử nhé. Có lỗi thì báo mình."),
            &[happy.clone(), proud.clone(), wink.clone()],
        );
        gives(&format!("Xong rồi![mood: proud] \t\r\n{code}\r\nTạm biệt nhé! [bye]\n"), &format!("Xong rồi!\r\n{code}\r\nTạm biệt nhé!"), &[proud.clone(), Cue::Bye]);
        gives("Còn hai việc: [mood: happy]\n- một [mood: wink]\n- hai", "Còn hai việc: \n- một \n- hai", &[happy.clone(), wink.clone()]);
        // Alone on its line it takes that with it: no answer begins with an empty one.
        gives(&format!("[mood: happy]\n\n{code}"), code, &[happy.clone()]);
        gives("Xong rồi.\n\n[mood: proud]\n\nCòn gì nữa không?", "Xong rồi.\n\nCòn gì nữa không?", &[proud.clone()]);
        gives("Xong rồi! [mood: proud]\n[mood: wink]\nCòn gì nữa không?", "Xong rồi! \nCòn gì nữa không?", &[proud, wink]);
    }

    #[test]
    fn a_sign_counts_where_it_was_asked_for() {
        gives("[wait]", "", &[Cue::Wait]);
        gives("[mood: calm] [Wait]\n", "", &[mood("calm", None), Cue::Wait]);
        gives("Ừ, mình nghe đây… [wait]", "Ừ, mình nghe đây…", &[Cue::Wait]);
        gives("Hẹn gặp lại nhé![bye]", "Hẹn gặp lại nhé!", &[Cue::Bye]);
        gives("Tạm biệt! [bye] [mood: love]", "Tạm biệt!", &[Cue::Bye, mood("love", None)]);
        gives("\n[speak][mood: happy] Ngày xưa…", "\nNgày xưa…", &[Cue::Speak, mood("happy", None)]);
        gives("[speak]", "", &[Cue::Speak]);
        // Somewhere else it is a word like any other.
        gives("[bye] là gì?", "[bye] là gì?", &[]);
        gives("[bye] Tạm biệt nhé!", "Tạm biệt nhé!", &[Cue::Bye]);
        gives("Tạm biệt nhé! [bye] 👋", "Tạm biệt nhé! 👋", &[Cue::Bye]);
        gives("Hẹn gặp lại [bye].", "Hẹn gặp lại .", &[Cue::Bye]);
        gives("Dấu ấy là “[bye]”", "Dấu ấy là “[bye]”", &[]);
        gives("Tạm biệt! [bye]\n\nPS: x", "Tạm biệt! [bye]\n\nPS: x", &[]);
        // Alone it is a reply only to somebody who speaks.
        for (text, signs, says) in [("[wait]", true, true), ("[wait]", false, false), ("[mood: love] [bye]", false, false), ("Tạm biệt! [bye]", false, true), ("[mood: happy]", true, false)] {
            assert_eq!(says_something(text, signs), says, "{text} {signs}");
        }
    }

    #[test]
    fn only_a_few_characters_are_held_back() {
        let mut f = Filter::default();
        let long = "Một câu dài có `mã` và [ngoặc] ".repeat(50);
        for (i, c) in long.chars().enumerate() {
            f.push(&c.to_string());
            assert!(f.held.chars().count() <= TAG_MAX, "{i}: {}", f.held);
        }
        // An open block of code goes out as it comes.
        f.push("\n```js\nconst a = 1;");
        assert_eq!(f.held, "");
    }

    #[test]
    fn other_brackets_stay() {
        for keep in ["a[0] = b[1]", "[moo", "[mood", "[mood: this is a long remark about a mood that never ends", "- [ ] việc", "[waiting] x"] {
            assert_eq!(strip(keep), (keep.to_string(), vec![]), "{keep}");
        }
        assert_eq!(strip("[wait]"), (String::new(), vec![Cue::Wait]));
        assert_eq!(strip("[mood: happy] [speak] Ngày xưa…"), ("Ngày xưa…".to_string(), vec![mood("happy", None), Cue::Speak]));
        assert_eq!(strip("[speaks softly] Suỵt"), ("[speaks softly] Suỵt".to_string(), vec![]));
        assert_eq!(strip("[mood: happy, wave] Tạm biệt nhé! [bye]"), ("Tạm biệt nhé!".to_string(), vec![mood("happy", Some("wave")), Cue::Bye]));
        assert_eq!(strip("[byebye] x"), ("[byebye] x".to_string(), vec![]));
        assert_eq!(strip("[mood: ] hi"), ("hi".to_string(), vec![]));
        assert_eq!(strip("[mood: happy, wink] Ôi").1, vec![mood("wink", None)]);
        assert_eq!(strip("[mood: sad/shy] Ôi"), ("Ôi".to_string(), vec![mood("sad", Some("shy"))]));
    }

    #[test]
    fn the_reminder_goes_into_text_and_into_parts() {
        let mut m = serde_json::json!({ "role": "user", "content": "chào" });
        remind(&mut m);
        assert!(m["content"].as_str().unwrap().starts_with("chào\n\n[Your face:"));
        let mut m = serde_json::json!({ "role": "user", "content": [{ "type": "text", "text": "xem ảnh" }] });
        remind(&mut m);
        assert_eq!(m["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_prompt_names_everything() {
        let p = prompt();
        assert!(MOODS.iter().chain(&MOVES).all(|n| p.contains(n)));
    }
}
