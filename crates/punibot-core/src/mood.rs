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
/// possible tag is held back until it is clear what it is.
#[derive(Debug, Default)]
pub struct Filter {
    held: String,
    /// A tag was just taken out (or nothing came yet): spaces after it go too.
    skip_space: bool,
}

/// `Ok(Some((cue, end)))`: a whole tag at the start of `s`; `Ok(None)`: not a tag; `Err`: cannot tell yet.
fn tag_at(s: &str) -> Result<Option<(Option<Cue>, usize)>, ()> {
    let low = s.to_ascii_lowercase();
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
        let mut rest = std::mem::take(&mut self.held);
        loop {
            if self.skip_space {
                let trimmed = rest.trim_start_matches([' ', '\n', '\r', '\t']);
                if trimmed.is_empty() {
                    rest.clear();
                    break;
                }
                rest = trimmed.to_string();
                self.skip_space = false;
            }
            let Some(at) = rest.find('[') else {
                text.push_str(&rest);
                rest.clear();
                break;
            };
            text.push_str(&rest[..at]);
            rest.drain(..at);
            match tag_at(&rest) {
                Ok(Some((cue, end))) => {
                    if !text.is_empty() {
                        out.push(Piece::Text(std::mem::take(&mut text)));
                    }
                    out.extend(cue.map(Piece::Cue));
                    rest.drain(..end);
                    self.skip_space = true;
                }
                Err(()) if !last => break,
                _ => {
                    text.push('[');
                    rest.drain(..1);
                }
            }
        }
        self.held = rest;
        if !text.is_empty() {
            out.push(Piece::Text(text));
        }
        out
    }
}

/// Whether a reply is more than a face: it has words, or a sign that stands for
/// them (`[wait]`, `[bye]`).
pub fn says_something(text: &str) -> bool {
    let (words, cues) = strip(text);
    !words.trim().is_empty() || cues.iter().any(|c| matches!(c, Cue::Wait | Cue::Bye))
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

    #[test]
    fn tags_are_taken_out_wherever_the_stream_is_cut() {
        let text = "[mood: happy, wave] Chào bạn! [laughs] Xem [tài liệu](http://a.b) và `[x]`.\n\n[Mood: wink]\nCòn gì nữa không? [mood:love]";
        let want = "Chào bạn! [laughs] Xem [tài liệu](http://a.b) và `[x]`.\n\nCòn gì nữa không?";
        let cues = vec![mood("happy", Some("wave")), mood("wink", None), mood("love", None)];
        assert_eq!(strip(text), (want.to_string(), cues.clone()));
        let chars: Vec<char> = text.chars().collect();
        for size in 1..9 {
            let mut f = Filter::default();
            let (mut got, mut seen) = (String::new(), Vec::new());
            let mut pieces = Vec::new();
            for c in chars.chunks(size) {
                pieces.extend(f.push(&c.iter().collect::<String>()));
            }
            pieces.extend(f.finish());
            for p in pieces {
                match p {
                    Piece::Text(t) => {
                        assert!(!t.to_lowercase().contains("mood"), "shown: {t:?}");
                        got.push_str(&t);
                    }
                    Piece::Cue(c) => seen.push(c),
                }
            }
            assert_eq!((got.trim_end(), &seen), (want, &cues), "pieces of {size}");
        }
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
