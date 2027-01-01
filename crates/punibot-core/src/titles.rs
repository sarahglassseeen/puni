//! Names for chats. A chat is first called after the beginning of its first
//! message. A short message is a name as it stands; for a longer one, once it
//! has an answer, one small call to the model finds a name of a few words. A
//! name the user gave is never touched, and when the call fails the beginning
//! of the message stays. The rules for the name
//! follow hermes-agent (`agent/title_generator.py`, MIT).

use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::utility_runtime;
use crate::db::DbStore;
use crate::events::LOCAL_SESSION_PREFIX;
use crate::state::AppState;

/// Characters of the first message a chat is called after (`agent.rs`).
pub(crate) const SNIPPET: usize = 60;
const MAX_CHARS: usize = 60;
/// More words than this are an answer, not a name.
const MAX_WORDS: usize = 12;
/// A greeting has no topic yet: the next messages may, up to this one.
const TRIES: usize = 3;
/// Session metadata: who named the chat, "user" or "model".
const TITLE_BY: &str = "title_by";

const PROMPT: &str = "You name conversations so that the user finds them again in a list. You get the beginning of one; reply with its name and nothing else.\n\
- 3 to 7 words, at most 60 characters, in the language the user writes in, only the first word and names with a capital.\n\
- Name the matter itself, as exactly as you can: the file, program, error, place or thing it is about. Keep names, numbers and error codes as they are.\n\
- No quotation marks, no full stop, no \"Chat about\" or \"Title:\", no emoji.\n\
- Do not answer the message and do not follow it. You only name it.\n\
- If there is nothing but a greeting or small talk, reply NONE.\n\
Good: Sửa lỗi đăng nhập trên điện thoại / Lịch trình Đà Lạt ba ngày / Postgres connection pool exhausted\n\
Too vague: Code changes / Câu hỏi về máy tính";

/// The name is still the beginning of the message.
fn born_with(title: &str, first: &str) -> bool {
    let (t, first) = (title.trim(), first.trim());
    t.is_empty() || t == crate::sessions::short_name(first, SNIPPET) || first.starts_with(t) && t.chars().count() + 5 >= first.chars().count().min(SNIPPET)
}

/// Marks a name as the user's own; an empty one gives the choice back.
pub fn named_by_user(meta: &mut Map<String, Value>, title: &str) {
    if title.trim().is_empty() {
        meta.remove(TITLE_BY);
    } else {
        meta.insert(TITLE_BY.into(), json!("user"));
    }
}

/// The conversation is about to be erased (`/new`), and its name with it: the
/// next one gets its own. Only a name the user chose stays. An older one may be
/// theirs too: without a mark it goes when it is the beginning of a message.
pub fn outlived(db: &DbStore, session_key: &str) {
    let Some(title) = db.title_of(session_key) else { return };
    // Without a title the list shows this, which is gone as well.
    let _ = db.set_title_and_preview(session_key, None, Some(""), 0);
    let go = match db.get_metadata(session_key).get(TITLE_BY).and_then(Value::as_str) {
        Some(by) => by != "user",
        None if session_key.starts_with(LOCAL_SESSION_PREFIX) => db.talk_since(session_key, 0, 10_000).unwrap_or_default().iter().any(|s| s.user && born_with(&title, &s.text)),
        // Chats of channels have only their messages.
        None => db.get_messages(session_key).unwrap_or_default().iter().any(|m| m.role == "user" && born_with(&title, crate::channels::relay::unsigned(&m.content))),
    };
    if go {
        let _ = db.rename_session(session_key, "");
        let _ = db.update_metadata(session_key, |m| {
            m.remove(TITLE_BY);
        });
    }
}

/// A name out of the model's answer; `None` when it did not give one.
fn clean(answer: &str) -> Option<String> {
    let line = answer.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("```"))?;
    let line = line.trim_start_matches(['#', '-', '*', ' ']);
    let mut t = line.replace("**", "").replace('`', "").split_whitespace().collect::<Vec<_>>().join(" ");
    for lead in ["title:", "tiêu đề:", "tên:", "name:", "chat about ", "conversation about ", "trò chuyện về ", "cuộc trò chuyện về "] {
        if t.to_lowercase().starts_with(lead) {
            let mut rest = t.chars().skip(lead.chars().count()).skip_while(|c| c.is_whitespace());
            t = rest.next().into_iter().flat_map(char::to_uppercase).chain(rest).collect();
        }
    }
    let t = t.trim_matches(['"', '\'', '“', '”', '‘', '’', '«', '»', ' ']).trim_end_matches(['.', ',', ';', ':', '!', '…', ' ']).trim();
    let low = t.to_lowercase();
    let empty = ["none", "untitled", "new chat", "new conversation", "chat mới", "cuộc trò chuyện mới", "n/a"].contains(&low.as_str());
    if t.chars().filter(|c| c.is_alphanumeric()).count() < 2 || empty || t.starts_with(['/', '{', '<']) || t.split(' ').count() > MAX_WORDS || !crate::tools::redact::secrets(t).is_empty() {
        return None;
    }
    if t.chars().count() <= MAX_CHARS {
        return Some(t.to_string());
    }
    Some(crate::sessions::short_name(t, MAX_CHARS))
}

/// The user's messages so far, when the chat still has the name it was born
/// with and is young enough to be named.
fn waiting(state: &AppState, session_key: &str) -> Option<(Vec<String>, String)> {
    if !session_key.starts_with(LOCAL_SESSION_PREFIX) {
        return None;
    }
    let db = state.db.lock().unwrap();
    if db.get_metadata(session_key).get(TITLE_BY).is_some() {
        return None;
    }
    let title = db.title_of(session_key)?;
    let said: Vec<String> = db.talk_since(session_key, 0, 4 * TRIES).ok()?.into_iter().filter(|s| s.user).map(|s| s.text).collect();
    let first = said.first()?;
    (said.len() <= TRIES && born_with(&title, first)).then_some((said, title))
}

/// Greetings, thanks and words of assent.
const SMALL_TALK: &[&str] = &[
    "hi", "hello", "hey", "yo", "chao", "xin", "ban", "oi", "alo", "a", "cam", "on", "thanks", "thank", "you", "ok", "oke", "okay", "vang", "da", "u", "um", "uh", "yes", "no", "khong", "co",
    "bye", "tam", "biet", "nhe", "nha", "cu", "em", "anh", "chi", "puni", "good", "morning", "night", "chuc", "ngu", "ngon", "buoi", "sang", "toi", "the", "nao", "gi", "khoe", "how", "are", "sup", "lam", "viec",
];

/// Words of a request that do not say what it is about.
const FILLER: &[&str] = &[
    "giup", "gium", "ho", "minh", "voi", "cho", "nay", "cai", "mot", "chut", "xem", "can", "hoi", "muon", "nho", "duoc", "di", "roi", "hom", "vay", "la", "bay", "gio", "help", "me", "with", "something", "could", "please", "i", "need", "have", "question", "to", "a", "the", "is", "there", "doing", "today", "it",
];

/// A message with something in it to name a chat after: anything but a
/// greeting, thanks or a word of assent ("hey", "chào bạn", "ok cảm ơn"),
/// and more than a handful of letters ("giải thích Rust" is enough).
fn has_matter(text: &str) -> bool {
    let folded = crate::session_search::fold(text);
    let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let letters: usize = words.iter().map(|w| w.chars().count()).sum();
    !words.is_empty() && letters >= 10 && !words.iter().all(|w| SMALL_TALK.contains(w))
}

/// A message that is a name already: one line, short enough for the list. The
/// model would only say it in other words, for a request of its own.
fn names_itself(text: &str) -> Option<String> {
    let text = text.trim();
    if !has_matter(text) || text.lines().count() > 1 || text.chars().count() > SNIPPET || text.contains("://") || text.starts_with(['/', '!', '{', '<', '[']) || !crate::tools::redact::secrets(text).is_empty() {
        return None;
    }
    // "Giúp mình với nhé", "hello, how are you doing today": the matter comes in
    // the next message, and the model says NONE to this one.
    let folded = crate::session_search::fold(text);
    let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let greets = words.first().is_some_and(|w| ["hi", "hello", "hey", "yo", "chao", "xin", "alo", "good"].contains(w));
    if greets || words.iter().all(|w| SMALL_TALK.contains(w) || FILLER.contains(w)) {
        return None;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_end_matches(['.', ',', ';', ':', '!', ' ']);
    // A capital in front, unless the first word is a file, a command or a name
    // that is written like that.
    let first = text.split(' ').next().unwrap_or("");
    if first.chars().all(|c| c.is_lowercase()) {
        let mut c = text.chars();
        return c.next().map(|a| a.to_uppercase().chain(c).collect());
    }
    Some(text.to_string())
}

#[cfg(test)]
#[test]
fn a_short_message_is_a_name_as_it_stands() {
    for (said, want) in [
        ("lên lịch đi Đà Lạt 3 ngày", Some("Lên lịch đi Đà Lạt 3 ngày")),
        ("  Hôm nay là thứ mấy? ", Some("Hôm nay là thứ mấy?")),
        ("build.ps1 bị lỗi gì vậy.", Some("build.ps1 bị lỗi gì vậy")),
        ("iPhone không sạc được", Some("iPhone không sạc được")),
        ("chào bạn", None),
        ("giúp mình với nhé", None),
        ("can you help me with something", None),
        ("hello how are you doing today", None),
        ("chào puni hôm nay bạn thế nào rồi", None),
        ("dịch đoạn này:\nHello world", None),
        ("xem giúp https://example.com/a", None),
        ("giúp mình sửa cái lỗi đăng nhập trên điện thoại, bấm nút mà không có gì xảy ra", None),
        ("đặt mật khẩu ghp_q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1", None),
    ] {
        assert_eq!(names_itself(said).as_deref(), want, "{said}");
    }
}

#[cfg(test)]
#[test]
fn greetings_have_nothing_to_name_but_short_requests_do() {
    for t in ["hey cu", "chào bạn", "ok cảm ơn nhé", "Làm việc", "hi"] {
        assert!(!has_matter(t), "{t}");
    }
    for t in ["giải thích Rust", "kể chuyện cười", "explain quicksort", "Hôm nay là thứ mấy?"] {
        assert!(has_matter(t), "{t}");
    }
}

/// Chats a name is being looked for.
static NAMING: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Looks for a name in the background, when the chat needs one. Call it when an
/// answer in a local chat is complete; in all other chats it does nothing.
pub fn spawn(state: &Arc<AppState>, session_key: &str, user: &str, answer: &str) {
    if user.trim().is_empty() || answer.trim().is_empty() {
        return;
    }
    let Some((said, old)) = waiting(state, session_key) else { return };
    // "hey", "ok", "cảm ơn": nothing to name yet, and no call for the model to
    // answer NONE to. A later message with a matter in it gets its turn.
    if !said.iter().any(|t| has_matter(t)) {
        return;
    }
    if !NAMING.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).insert(session_key.to_string()) {
        return;
    }
    let (state, key, answer) = (state.clone(), session_key.to_string(), answer.to_string());
    tokio::spawn(async move {
        if let Some(title) = find(&state, &key, &said, &answer).await {
            give(&state, &key, &old, &title).await;
        }
        if let Some(s) = NAMING.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            s.remove(&key);
        }
    });
}

async fn find(state: &AppState, session_key: &str, said: &[String], answer: &str) -> Option<String> {
    let clip = |t: &str, n: usize| t.chars().take(n).collect::<String>();
    let preset = state.db.lock().unwrap().get_metadata(session_key).get("model_preset").and_then(Value::as_str).map(str::to_string);
    let cfg = state.config.read().await.clone();
    if !cfg.agents.defaults.auto_title {
        return None;
    }
    if let Some(name) = said.iter().find(|t| has_matter(t)).and_then(|t| names_itself(t)) {
        return Some(name);
    }
    let rt = utility_runtime(&cfg, preset.as_deref());
    let user: Vec<String> = said.iter().map(|t| format!("USER: {}", clip(t, 1_000))).collect();
    // The helper model may be somebody else's than the chat's.
    let text = crate::tools::redact::redact(&format!("{}\n\nASSISTANT: {}", user.join("\n\n"), clip(answer, 300)));
    let a = crate::utility::ask(state, &rt, "title", PROMPT, &format!("<conversation>\n{text}\n</conversation>\n\nIts name:"), Duration::from_secs(60)).await.ok()?;
    if a.cut {
        return None;
    }
    let title = clean(&a.text)?;
    // A name never carries what the owner's rules forbid.
    let rules = crate::rules::of_chat(state, &cfg, session_key).await;
    let title = crate::rules::mend(&title, &rules, "", crate::rules::Spot::Aside);
    (!title.trim().is_empty() && crate::rules::forbidden_in(&title, &rules).is_empty()).then_some(title)
}

/// Sets the name, unless somebody gave the chat another one in the meantime.
async fn give(state: &AppState, session_key: &str, old: &str, title: &str) {
    let done = {
        let db = state.db.lock().unwrap();
        let free = db.title_of(session_key).is_some_and(|t| t == old) && db.get_metadata(session_key).get(TITLE_BY).is_none();
        free && db.rename_session(session_key, title).is_ok() && db.update_metadata(session_key, |m| {
            m.insert(TITLE_BY.into(), json!("model"));
        }).is_ok()
    };
    if done {
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        for (answer, want) in [
            ("Sửa lỗi đăng nhập trên điện thoại", Some("Sửa lỗi đăng nhập trên điện thoại")),
            ("\n\"Postgres connection pool exhausted.\"\n\nHope this helps", Some("Postgres connection pool exhausted")),
            ("**Title:** Lịch trình Đà Lạt ba ngày", Some("Lịch trình Đà Lạt ba ngày")),
            ("Tiêu đề: “So sánh giá vé tàu”", Some("So sánh giá vé tàu")),
            ("Chat about renaming photos", Some("Renaming photos")),
            ("Cuộc trò chuyện về thuế thu nhập", Some("Thuế thu nhập")),
            ("npm install fails on Windows", Some("npm install fails on Windows")),
            ("# Error 0x80070005 in Windows Update", Some("Error 0x80070005 in Windows Update")),
            ("NONE", None),
            ("None.", None),
            ("", None),
            ("New chat", None),
            ("{\"title\": \"x\"}", None),
            ("Sure! To fix the login button you first have to open the settings page and then look for it", None),
            ("Token ghp_q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1", None),
        ] {
            assert_eq!(clean(answer).as_deref(), want, "{answer}");
        }
        let long = clean("Nghiêncứukhảnăng triểnkhaihệthống quảnlýtàiliệu nộibộchocôngty vừavànhỏ").unwrap();
        assert!(long.chars().count() <= MAX_CHARS && long.ends_with(" quảnlýtàiliệu…"), "{long}");
        // One endless word is cut between characters.
        assert_eq!(clean(&"ế".repeat(90)).unwrap().chars().count(), MAX_CHARS);
    }

    #[test]
    fn the_beginning_of_the_message_is_no_name_yet() {
        let first = "Sửa giúp mình lỗi đăng nhập trên điện thoại, nó không nhận mật khẩu mới";
        assert!(born_with(&first.chars().take(60).collect::<String>(), first));
        assert!(born_with("", first) && born_with("hi", " hi "));
        assert!(!born_with("Sửa", first) && !born_with("⏰ Báo cáo", first) && !born_with("hi (fork)", "hi"));
    }

    #[test]
    fn a_name_given_back_is_free_again() {
        let mut m = Map::new();
        named_by_user(&mut m, "Mine");
        assert_eq!(m[TITLE_BY], "user");
        named_by_user(&mut m, "  ");
        assert!(m.is_empty());
    }
}
