//! What a chat was shown of the memory. Both files stand in the system prompt,
//! in front of everything that was said: with one line more in them the
//! provider would read the whole chat anew (December 23, 2026: 41,600 of
//! 41,600 characters for one line PUNI had kept). So a chat goes on with the
//! text it began with, and what has changed since is told behind it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::db::StoredMessage;

/// For how long after its last turn: by then most providers have forgotten the
/// chat anyway.
const KEPT: Duration = Duration::from_secs(2 * 3600);
/// More than this many characters are no news: then the files are shown anew.
const MOST: usize = 2_000;

/// How the note begins that tells a chat what has changed.
const NEWS: &str = "What you remember has changed since the list in your instructions was made.";

/// The memory as one chat knows it.
pub struct Known {
    /// In its prompt.
    shown: String,
    /// ... and with what it was told since.
    told: String,
    at: Instant,
    /// How much of the chat a checkpoint has replaced, and how long it was: when
    /// something of it is gone, what it was told may be gone as well.
    upto: usize,
    len: usize,
    /// What it knew before the last news, and how long it was then. When it is
    /// that long again, the news went with the message it stood behind.
    before: Option<(String, usize)>,
}

pub type Chats = Mutex<HashMap<String, Known>>;

/// The entries of a memory part: its lines, but for the headings with their
/// figures.
fn entries(block: &str) -> impl Iterator<Item = &str> {
    block.lines().map(str::trim).filter(|l| l.len() > 2 && !l.starts_with(['#', '[', '(']))
}

/// The memory part of the next request of this chat, where the files say `now`,
/// and what to tell it. `upto`, `len`: see [`Known`]; `own`: what it has called
/// the memory tool with ([`own_calls`]): that stands in the chat already.
pub fn for_chat(chats: &Chats, key: &str, now: String, (upto, len): (usize, usize), own: &str) -> (String, Option<String>) {
    let mut chats = chats.lock().unwrap_or_else(|p| p.into_inner());
    chats.retain(|_, k| k.at.elapsed() < KEPT);
    let anew = |now: String| Known { shown: now.clone(), told: now, at: Instant::now(), upto, len, before: None };
    let Some(k) = chats.get_mut(key).filter(|k| k.upto == upto && (k.len <= len || k.before.as_ref().is_some_and(|b| b.1 == len))) else {
        chats.insert(key.to_string(), anew(now.clone()));
        return (now, None);
    };
    if k.len > len {
        // Told once more behind the next message: the prompt can stay.
        if let Some((told, _)) = k.before.take() {
            k.told = told;
        }
    }
    (k.at, k.len) = (Instant::now(), len);
    if k.told == now {
        return (k.shown.clone(), None);
    }
    let differs = |a: &str, b: &str| -> Vec<String> {
        let there: std::collections::HashSet<&str> = entries(b).collect();
        entries(a).filter(|l| !there.contains(l)).map(str::to_string).collect()
    };
    let (mut new, mut gone) = (differs(&now, &k.told), differs(&k.told, &now));
    // Its own doing it knows. (An entry may be written a little differently.)
    let its_own = |l: &String| {
        let words: String = l.trim_start_matches(['-', '*', ' ']).chars().take(40).collect();
        own.contains(words.trim())
    };
    new.retain(|l| !its_own(l));
    if !own.is_empty() {
        gone.clear();
    }
    if new.iter().chain(&gone).map(|l| l.chars().count() + 3).sum::<usize>() > MOST {
        *k = anew(now.clone());
        return (now, None);
    }
    let before = std::mem::replace(&mut k.told, now);
    let list = |head: &str, l: &[String]| if l.is_empty() { String::new() } else { format!("\n{head}\n{}", l.join("\n")) };
    let news = format!("{}{}", list("New:", &new), list("No longer there:", &gone));
    if !news.is_empty() {
        // It is told behind the message that comes next, and goes with it.
        k.len = len + 1;
        k.before = Some((before, len));
    }
    (k.shown.clone(), (!news.is_empty()).then(|| format!("{NEWS} This is background, not a request.{news}")))
}

/// Takes out of the stored conversation of a group what the app has told the
/// model from the memory: versions up to 0.7.2 did so there too. (`added` holds
/// nothing else in a channel, since the note for spoken messages is the app's.)
pub fn leave_out(history: &mut [StoredMessage]) {
    for u in history.iter_mut().filter_map(|m| m.unseen.as_mut()) {
        u.added.clear();
        u.notes.retain(|n| !n.contains(NEWS));
    }
}

/// Everything the chat has called the memory tool with since the user wrote the
/// message before this one.
pub fn own_calls(history: &[StoredMessage]) -> String {
    fn words(v: &Value, out: &mut String) {
        match v {
            Value::String(s) => {
                out.push_str(s);
                out.push('\n');
            }
            Value::Array(a) => a.iter().for_each(|v| words(v, out)),
            Value::Object(o) => o.values().for_each(|v| words(v, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    let since = history.iter().rev().take_while(|m| m.role != "user" || crate::context::automatic(&m.content)).filter_map(|m| m.tool_calls.as_ref()?.as_array());
    for (_, args) in since.flatten().map(crate::tools::stored_call).filter(|(n, _)| n == "memory") {
        words(&args, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_chat_goes_on_with_the_text_it_began_with() {
        let chats = Chats::default();
        let block = |list: &[&str]| format!("# Memory\n\n## USER ({} of 3,000 characters)\n\n{}", list.len(), list.join("\n"));
        let said = std::cell::Cell::new(0);
        let ask = |now: &[&str], upto: usize, own: &str| {
            said.set(said.get() + 2);
            for_chat(&chats, "a", block(now), (upto, said.get()), own)
        };
        let first = block(&["- Tên là Lan."]);
        assert_eq!(ask(&["- Tên là Lan."], 0, ""), (first.clone(), None));
        assert_eq!(ask(&["- Tên là Lan."], 0, ""), (first.clone(), None));
        // It has kept something itself: that stands in the chat.
        assert_eq!(ask(&["- Tên là Lan.", "- Thích câu trả lời ngắn."], 0, "add\nuser\nThích câu trả lời ngắn.\n"), (first.clone(), None));
        // Another chat did, and took something away: that is told once.
        let (shown, news) = ask(&["- Thích câu trả lời ngắn.", "- Dùng pnpm."], 0, "");
        let news = news.unwrap();
        assert!(shown == first && news.contains("New:\n- Dùng pnpm.") && news.ends_with("No longer there:\n- Tên là Lan.") && !news.contains("ngắn") && !news.contains("characters)"), "{news}");
        assert_eq!(ask(&["- Thích câu trả lời ngắn.", "- Dùng pnpm."], 0, ""), (first, None));
        // Too much for a note, or the chat begins anew behind a checkpoint.
        let long = format!("- {}", "x".repeat(MOST));
        assert_eq!(ask(&[&long], 0, ""), (block(&[&long]), None));
        assert_eq!(ask(&["- Dùng pnpm."], 8, ""), (block(&["- Dùng pnpm."]), None));
        assert_eq!(for_chat(&chats, "b", block(&["- B"]), (0, 0), "").0, block(&["- B"]), "every chat has its own");
        // `/new`, or an earlier message written anew: what it was told is gone.
        assert_eq!(for_chat(&chats, "a", block(&["- C"]), (8, 1), ""), (block(&["- C"]), None));
    }

    /// Another chat has kept something, this one was told behind a message, and
    /// that message is edited, or was a run with nothing to tell: the next one
    /// has to come with it as well. The prompt stays, or all of the chat would be
    /// read anew.
    #[test]
    fn news_is_not_lost_with_the_message_it_stood_behind() {
        let (chats, first, now) = (Chats::default(), "- Tên là Lan.".to_string(), "- Tên là Lan.\n- Dùng pnpm.".to_string());
        let ask = |now: &str, len: usize| for_chat(&chats, "a", now.to_string(), (0, len), "");
        assert_eq!(ask(&first, 2), (first.clone(), None));
        let told = |(shown, news): (String, Option<String>)| shown == first && news.is_some_and(|n| n.contains("New:\n- Dùng pnpm."));
        for _ in 0..3 {
            assert!(told(ask(&now, 4)), "the chat is as long as before it was told");
        }
        // Also when that message is edited later on.
        assert_eq!(ask(&now, 6), (first.clone(), None));
        assert!(told(ask(&now, 4)));
        // More than that is gone: nobody knows what else was told there.
        assert_eq!(ask(&now, 2), (now.clone(), None));
        // The usual way: the message stays, and the list with it.
        assert_eq!(for_chat(&chats, "b", first.clone(), (0, 2), ""), (first.clone(), None));
        assert!(for_chat(&chats, "b", now.clone(), (0, 4), "").1.is_some());
        for len in [5, 6, 6] {
            assert_eq!(for_chat(&chats, "b", now.clone(), (0, len), ""), (first.clone(), None));
        }
    }

    #[test]
    fn its_own_calls_are_those_since_the_last_message() {
        let m = |role: &str, calls: Option<Value>| StoredMessage { role: role.into(), content: "nhớ giúp mình".into(), tool_calls: calls, tool_call_id: None, name: None, media: None, created_at_ms: 0, unseen: None };
        let call = |name: &str, args: Value| json!([{ "id": "1", "function": { "name": name, "arguments": args.to_string() } }]);
        let history = [
            m("user", None), m("assistant", Some(call("memory", json!({ "content": "cũ" })))), m("user", None), m("assistant", Some(call("memory", json!({ "operations": [{ "action": "add", "content": "Dùng \"pnpm\"" }] })))), m("tool", None),
            m("assistant", Some(call("call_tool", json!({ "name": "memory", "arguments": { "content": "mới" } })))), m("assistant", Some(call("exec", json!({ "command": "ls" })))), m("assistant", None),
        ];
        let own = own_calls(&history);
        assert!(own.contains("Dùng \"pnpm\"") && own.contains("mới") && !own.contains("cũ") && !own.contains("ls"), "{own}");
    }
}
