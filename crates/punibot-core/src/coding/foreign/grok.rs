//! Grok CLI (xAI): `$GROK_HOME`, else `~/.grok`, keeps one folder per
//! conversation, `sessions/<working folder, URL-encoded>/<session id>/` (a
//! group whose encoded name would be too long is a slug, with the folder in
//! its `.cwd` file). `summary.json` is the index entry: `info {id, cwd}`,
//! `generated_title`, `updated_at`, and for a fork or a helper
//! `parent_session_id` and `session_kind: "subagent_fork"`; those are left
//! out, a fork's transcript begins with a copy of its parent's.
//!
//! `chat_history.jsonl` is what the model is sent, one `{type, …}` per line:
//! `system`; `user` with `content` parts, where what a person typed carries
//! `prompt_index` and sits in `<user_query>` (notes about attached pictures
//! and skills around it), while the other user lines are harness context
//! (`<user_info>`, `<rules>`, or a `synthetic_reason` such as
//! `system_reminder`, `project_instructions`, `goal_summary`); `reasoning`
//! (encrypted); `assistant` (`content` text, `tool_calls [{id, name,
//! arguments}]`); `tool_result {tool_call_id, content}`, a failure beginning
//! with "Error"; `backend_tool_call` (a search Grok's server ran, with no
//! result here). Grok's own docs say `/rewind` and `/compact` cut the file to
//! what the conversation became, so it holds only the branch it ended on. A
//! prompt sent again after a failed call is written twice with the same
//! `prompt_index`: it is kept once.

use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use super::{clip, content_text, modified_ms, read_json, read_lines, strip_envelopes, subdirs, Candidate, Msg};

/// Grok's folder: `$GROK_HOME`, else `~/.grok`.
fn grok_dir(base: &Path) -> PathBuf {
    super::env_dir("GROK_HOME").unwrap_or_else(|| base.join(".grok"))
}

/// Conversations of Grok CLI, newest first, listed from their `summary.json`;
/// a transcript is only skimmed for its number of turns.
pub(super) fn list(base: &Path) -> Vec<Candidate> {
    list_in(&grok_dir(base))
}

fn list_in(home: &Path) -> Vec<Candidate> {
    let mut out = Vec::new();
    for group in subdirs(&home.join("sessions")) {
        let mut folder: Option<String> = None;
        for dir in subdirs(&group) {
            let history = dir.join("chat_history.jsonl");
            if !history.is_file() {
                continue;
            }
            // Without its index entry a helper's session cannot be told from
            // a chat: it waits until Grok has written one.
            let Some(summary) = read_json(&dir.join("summary.json")) else { continue };
            if is_side_session(&summary) {
                continue;
            }
            let cwd = summary
                .pointer("/info/cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| folder.get_or_insert_with(|| group_folder(&group)).clone());
            let modified = ["updated_at", "last_active_at"]
                .iter()
                .filter_map(|k| summary.get(*k).and_then(Value::as_str))
                .find_map(|t| chrono::DateTime::parse_from_rfc3339(t.trim()).ok())
                .map(|t| t.timestamp_millis())
                .unwrap_or_else(|| modified_ms(&history));
            let turns = turns_known(&history);
            out.push(Candidate { source: "grok", path: history, id: String::new(), modified_ms: modified, cwd: Some(cwd), title: title_of(&summary), turns: Some(turns) });
        }
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| b.path.cmp(&a.path)));
    out
}

/// A fork or a helper's session: Grok shows them under their parent.
fn is_side_session(summary: &Value) -> bool {
    let parent = summary.get("parent_session_id").is_some_and(|p| !p.is_null() && p.as_str() != Some(""));
    let kind = summary.get("session_kind").and_then(Value::as_str).unwrap_or("").to_lowercase();
    parent || kind.contains("subagent") || kind.contains("fork")
}

/// The title Grok shows: a name given with `/rename`, else the generated one
/// (first line, 80 characters). `None` lets the first prompt stand in.
fn title_of(summary: &Value) -> Option<String> {
    ["title", "generated_title", "session_summary"]
        .iter()
        .filter_map(|k| summary.get(*k).and_then(Value::as_str))
        .filter_map(|t| t.lines().map(str::trim).find(|l| !l.is_empty()))
        .next()
        .map(|t| t.chars().take(80).collect())
}

/// The working folder of a group: its `.cwd` file, else its encoded name.
fn group_folder(group: &Path) -> String {
    if let Ok(t) = fs::read_to_string(group.join(".cwd")) {
        let t = t.trim_start_matches('\u{feff}').trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    percent_decoded(&group.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
}

/// `C%3A%5CUsers%5CPC` → `C:\Users\PC`.
fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() {
            if let Some(byte) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------------------------------------------------------------------------
// Transcripts

/// Whether a `user` line is a prompt a person typed.
fn is_prompt(v: &Value) -> bool {
    v.get("prompt_index").is_some_and(|p| !p.is_null()) && v.get("synthetic_reason").is_none_or(|r| r.is_null() || r.as_str() == Some(""))
}

/// What a person typed, out of a prompt line: the `<user_query>` without
/// harness tags (a "prompt" that is only a reminder comes out empty), and a
/// note for each picture.
fn prompt_text(v: &Value) -> String {
    const OPEN: &str = "<user_query>";
    let mut texts: Vec<&str> = Vec::new();
    let mut pictures = 0;
    match v.get("content") {
        Some(Value::String(s)) => texts.push(s),
        Some(Value::Array(parts)) => {
            for p in parts {
                match p.get("type").and_then(Value::as_str) {
                    Some("text") => texts.extend(p.get("text").and_then(Value::as_str)),
                    Some("image" | "image_url" | "input_image") => pictures += 1,
                    None => texts.extend(p.as_str()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let all = texts.join("\n");
    // From the first opening tag to the last closing one, so a typed
    // `</user_query>` stays in the words.
    let typed = match (all.find(OPEN), all.rfind("</user_query>")) {
        (Some(s), Some(e)) if e >= s + OPEN.len() => &all[s + OPEN.len()..e],
        (Some(s), None) => &all[s + OPEN.len()..],
        _ => all.as_str(),
    };
    let mut text = strip_envelopes(typed);
    for _ in 0..pictures {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[image]");
    }
    text
}

/// A transcript's messages, as written (before `repair`).
pub(super) fn parse(lines: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    // (prompt_index, words) of the prompt with no answer after it yet.
    let mut last_prompt: Option<(Value, String)> = None;
    let mut clock = super::Clock::default();
    for v in lines {
        clock.tick(&mut out, v);
        match v.get("type").and_then(Value::as_str) {
            Some("user") if is_prompt(v) => {
                let text = prompt_text(v);
                if text.is_empty() {
                    continue;
                }
                let key = (v["prompt_index"].clone(), text);
                // Sent again after a failed call: the same prompt once.
                if last_prompt.as_ref() == Some(&key) {
                    continue;
                }
                out.push(Msg::text("user", key.1.clone()));
                last_prompt = Some(key);
            }
            Some("assistant") => {
                let mut msg = Msg::text("assistant", v.get("content").map(content_text).unwrap_or_default().trim().to_string());
                for c in v.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let id = c.get("id").or_else(|| c.get("call_id")).and_then(Value::as_str).unwrap_or("").to_string();
                    let name = c.get("name").or_else(|| c.pointer("/function/name")).and_then(Value::as_str).unwrap_or("tool").to_string();
                    let args = match c.get("arguments").or_else(|| c.pointer("/function/arguments")) {
                        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                        Some(Value::String(_) | Value::Null) | None => "{}".into(),
                        Some(a) => a.to_string(),
                    };
                    names.insert(id.clone(), name.clone());
                    msg.calls.push((id, name, args));
                }
                if !msg.content.is_empty() || !msg.calls.is_empty() {
                    out.push(msg);
                    last_prompt = None;
                }
            }
            Some("tool_result") => {
                let id = v.get("tool_call_id").and_then(Value::as_str).unwrap_or("").to_string();
                let mut body = v.get("content").map(content_text).unwrap_or_default();
                // Grok writes no flag (a failure reads "Error calling tool …");
                // take one if a version does.
                let failed = v.get("is_error").or_else(|| v.get("isError")).and_then(Value::as_bool) == Some(true);
                if failed && !body.starts_with("Error") {
                    body = format!("Error: {body}");
                }
                let name = names.get(&id).cloned();
                out.push(Msg::tool(id, name, clip(&body)));
            }
            // system, harness user lines, reasoning, backend_tool_call.
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

/// The messages of one conversation, as written (before `repair`).
pub(super) fn messages(path: &Path, _id: &str) -> Vec<Msg> {
    parse(&read_lines(path, None))
}

// ---------------------------------------------------------------------------
// Counting turns without building the messages

/// Enough of a transcript line to count it.
#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    prompt_index: Option<IgnoredAny>,
    #[serde(default, deserialize_with = "filled")]
    content: bool,
    #[serde(default, deserialize_with = "filled")]
    tool_calls: bool,
}

/// Whether a value has something in it (words that are not blank, a list or
/// an object with entries), read without keeping it.
fn filled<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    struct Filled;
    impl<'de> Visitor<'de> for Filled {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("any value")
        }
        fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<bool, E> {
            Ok(!s.trim().is_empty())
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<bool, E> {
            Ok(false)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<bool, A::Error> {
            let mut any = false;
            while seq.next_element::<IgnoredAny>()?.is_some() {
                any = true;
            }
            Ok(any)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            let mut any = false;
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
                any = true;
            }
            Ok(any)
        }
    }
    d.deserialize_any(Filled)
}

/// Lines a count never looks into (Grok writes `type` first; written in
/// another order they are read as a [`Head`] and count for nothing all the same).
const UNCOUNTED: [&[u8]; 4] = [br#"{"type":"tool_result""#, br#"{"type":"reasoning""#, br#"{"type":"system""#, br#"{"type":"backend_tool_call""#];

/// A JSON line, with lone surrogate escapes replaced as `read_lines` does.
fn from_line<T: serde::de::DeserializeOwned>(line: &str) -> Option<T> {
    serde_json::from_str(line).ok().or_else(|| (line.contains("\\ud") || line.contains("\\uD")).then(|| serde_json::from_str(&super::lone_surrogates_replaced(line)).ok()).flatten())
}

/// [`turns_in`], remembered while the file's (modified, size) stays the same:
/// listing again (the sync pass, once a minute) skims only what changed.
fn turns_known(path: &Path) -> usize {
    type Seen = HashMap<PathBuf, ((i64, u64), usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let at = super::stamp(path);
    if let Some(&(seen, n)) = SEEN.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(path)) {
        if seen == at {
            return n;
        }
    }
    let n = turns_in(path);
    SEEN.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), (at, n));
    n
}

/// The turns of a transcript, as `count_turns` counts what [`parse`] makes of
/// it, without making it: prompts are read whole, answers only far enough to
/// know whether they have words or calls, tool results and reasoning not at all.
fn turns_in(path: &Path) -> usize {
    let Ok(f) = fs::File::open(path) else { return 0 };
    let mut reader = BufReader::new(f);
    let mut buf = Vec::new();
    let mut turns = 0;
    let mut last_prompt: Option<(Value, String)> = None;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if UNCOUNTED.iter().any(|p| buf.starts_with(p)) {
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        let Some(head) = from_line::<Head>(line) else { continue };
        match head.kind.as_str() {
            "user" if head.prompt_index.is_some() => {
                let Some(v) = from_line::<Value>(line) else { continue };
                if !is_prompt(&v) {
                    continue;
                }
                let text = prompt_text(&v);
                if text.is_empty() {
                    continue;
                }
                let key = (v["prompt_index"].clone(), text);
                if last_prompt.as_ref() != Some(&key) {
                    turns += 1;
                    last_prompt = Some(key);
                }
            }
            "assistant" => {
                if head.content {
                    turns += 1;
                }
                if head.content || head.tool_calls {
                    last_prompt = None;
                }
            }
            _ => {}
        }
    }
    turns
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prompt(i: i64, text: &str) -> Value {
        json!({"type":"user","content":[{"type":"text","text":format!("<user_query>\n{text}\n</user_query>")}],"prompt_index":i})
    }

    fn transcript() -> Vec<Value> {
        vec![
            json!({"type":"system","content":"You are Grok, a coding agent."}),
            json!({"type":"user","content":[{"type":"text","text":"<user_info>\nOS Version: windows\n</user_info>\n<git_status>clean</git_status>"}]}),
            json!({"type":"user","content":[{"type":"text","text":"<system-reminder>Be brief.</system-reminder>"}],"synthetic_reason":"system_reminder"}),
            json!({"type":"user","content":[{"type":"text","text":"<user_query>\nfix the parser\n</user_query>\n<image_files>\nC:\\shot.png\n</image_files>"},{"type":"image","url":"data:image/png;base64,AAAA"}],"prompt_index":0}),
            json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"xyz","status":"completed"}),
            json!({"type":"assistant","content":"","tool_calls":[{"id":"call-1","name":"read_file","arguments":"{\"target_file\":\"a.rs\"}"},{"id":"call-2","name":"run_terminal_cmd","arguments":"{\"command\":\"cargo check\"}"}],"model_id":"grok-4.5"}),
            json!({"type":"tool_result","tool_call_id":"call-1","content":"1| fn a() {}"}),
            json!({"type":"tool_result","tool_call_id":"call-2","content":"Error calling tool 'run_terminal_cmd': exit code 101"}),
            json!({"type":"backend_tool_call","kind":{"tool_type":"web_search","action":{"type":"search","query":"parser"},"id":"ws_1","status":"completed"}}),
            json!({"type":"assistant","content":"Fixed the parser.","model_id":"grok-4.5"}),
            // A reminder Grok put where a prompt goes: nobody typed it.
            prompt(1, "<system-reminder>\n<task_completion_discipline>finish</task_completion_discipline>\n</system-reminder>"),
            prompt(2, "now add a test"),
            // The same prompt sent again after a failed call.
            prompt(2, "now add a test"),
            json!({"type":"user","content":[{"type":"text","text":"<rules>\n<user_rule>use tabs</user_rule>\n</rules>"}]}),
            json!({"type":"assistant","content":"Adding it.","tool_calls":[{"id":"call-3","name":"edit_file","arguments":"{\"path\":\"t.rs\"}"}],"model_id":"grok-4.5"}),
            // The turn was stopped before call-3 had a result.
            json!({"type":"user","content":[{"type":"text","text":"<user_query>stop, use the other file</user_query>"}],"prompt_index":3,"prior_turn_interrupt":"mid_turn_abort"}),
            json!({"type":"assistant","content":"Done.","model_id":"grok-4.5"}),
        ]
    }

    #[test]
    fn keeps_typed_prompts_answers_and_tool_steps() {
        let m = super::super::repair(parse(&transcript()));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant", "user", "assistant", "tool", "user", "assistant"]);
        assert_eq!(m[0].content, "fix the parser\n[image]");
        assert_eq!(m[1].calls.len(), 2);
        assert_eq!(m[1].calls[0], ("call-1".to_string(), "read_file".to_string(), r#"{"target_file":"a.rs"}"#.to_string()));
        assert_eq!((m[2].call_id.as_deref(), m[2].name.as_deref(), m[2].content.as_str()), (Some("call-1"), Some("read_file"), "1| fn a() {}"));
        assert!(m[3].content.starts_with("Error") && m[3].name.as_deref() == Some("run_terminal_cmd"));
        assert_eq!(m[4].content, "Fixed the parser.");
        assert_eq!(m[5].content, "now add a test");
        assert_eq!((m[6].content.as_str(), m[6].calls[0].1.as_str()), ("Adding it.", "edit_file"));
        // A call without a result keeps a placeholder.
        assert_eq!((m[7].call_id.as_deref(), m[7].content.as_str()), (Some("call-3"), super::super::NO_RESULT));
        assert_eq!(m[8].content, "stop, use the other file");
        assert_eq!(super::super::count_turns(&m), 6);
        assert_eq!(super::super::first_subject(&m), "fix the parser");
    }

    #[test]
    fn a_flagged_failure_reads_as_an_error_and_a_retry_with_new_words_stays() {
        let lines = vec![
            prompt(0, "delete the build folder"),
            json!({"type":"assistant","content":"","tool_calls":[{"id":"c9","name":"run_terminal_cmd","arguments":{"command":"rm -r build"}}]}),
            json!({"type":"tool_result","tool_call_id":"c9","content":[{"type":"text","text":"denied"}],"is_error":true}),
            // Two prompts with one index but different words: both were sent.
            prompt(1, "first wording"),
            prompt(1, "second wording"),
            json!({"type":"assistant","content":"OK."}),
        ];
        let m = super::super::repair(parse(&lines));
        let texts: Vec<&str> = m.iter().map(|x| x.content.as_str()).collect();
        assert_eq!(texts, ["delete the build folder", "", "Error: denied", "first wording", "second wording", "OK."]);
        assert_eq!(m[1].calls[0].2, r#"{"command":"rm -r build"}"#);
    }

    fn write_session(dir: &Path, summary: Option<Value>, lines: &[Value]) {
        fs::create_dir_all(dir).unwrap();
        if let Some(s) = summary {
            fs::write(dir.join("summary.json"), s.to_string()).unwrap();
        }
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(dir.join("chat_history.jsonl"), text.join("\n") + "\n").unwrap();
    }

    #[test]
    fn lists_from_the_summaries_and_hides_forks_and_helpers() {
        let home = std::env::temp_dir().join(format!("puni-grok-{}", uuid::Uuid::new_v4().simple()));
        let sessions = home.join("sessions");
        let app = sessions.join("C%3A%5Cwork%5Capp");
        write_session(
            &app.join("0198-main"),
            Some(json!({"info":{"id":"0198-main","cwd":"C:\\work\\app"},"generated_title":"Fix the parser\nand more","session_summary":"Fix the parser","updated_at":"2026-01-02T00:00:00.000000000Z","num_chat_messages":17})),
            &transcript(),
        );
        // A fork starts with a copy of its parent's conversation.
        write_session(
            &app.join("0198-fork"),
            Some(json!({"info":{"id":"0198-fork","cwd":"C:\\work\\app"},"generated_title":"Fork","updated_at":"2026-01-05T00:00:00Z","parent_session_id":"0198-main","session_kind":"subagent_fork"})),
            &transcript(),
        );
        write_session(&app.join("0198-helper"), Some(json!({"info":{"id":"0198-helper"},"updated_at":"2026-01-05T00:00:00Z","session_kind":"subagent_fork"})), &transcript());
        // No index entry yet.
        write_session(&app.join("0198-new"), None, &transcript());
        // A group with a long folder name keeps the folder in `.cwd`.
        let long = sessions.join("very-long-folder-1a2b3c");
        write_session(
            &long.join("0198-long"),
            Some(json!({"info":{"id":"0198-long"},"updated_at":"2026-01-01T00:00:01.5Z"})),
            &[json!({"type":"system","content":"x"}), prompt(0, "hello there"), json!({"type":"assistant","content":"Hi."})],
        );
        fs::write(long.join(".cwd"), "C:\\very\\long\\folder\n").unwrap();
        fs::write(long.join("prompt_history.jsonl"), "").unwrap();
        // Only harness lines: nothing to import.
        write_session(
            &sessions.join("C%3A%5Cwork%5Cempty").join("0198-empty"),
            Some(json!({"info":{"id":"0198-empty"},"generated_title":"","updated_at":"2026-01-03T00:00:00Z"})),
            &[json!({"type":"system","content":"x"}), json!({"type":"user","content":[{"type":"text","text":"<user_info>x</user_info>"}]})],
        );
        fs::write(sessions.join("session_search.sqlite"), "").unwrap();

        let list = list_in(&home);
        let names: Vec<String> = list.iter().map(|c| c.path.parent().unwrap().file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, ["0198-empty", "0198-main", "0198-long"]);
        assert!(list.iter().all(|c| c.source == "grok" && c.id.is_empty() && c.path.ends_with("chat_history.jsonl")));

        let empty = &list[0];
        assert_eq!((empty.turns, empty.title.as_deref(), empty.cwd.as_deref()), (Some(0), None, Some("C:\\work\\empty")));

        let main = &list[1];
        assert_eq!(main.cwd.as_deref(), Some("C:\\work\\app"));
        assert_eq!(main.title.as_deref(), Some("Fix the parser"));
        assert_eq!(main.modified_ms, 1_767_312_000_000);
        // The skim counts what the parse makes.
        let parsed = messages(&main.path, "");
        assert_eq!(main.turns, Some(super::super::count_turns(&parsed)));
        assert_eq!(main.turns, Some(6));

        let long = &list[2];
        assert_eq!((long.cwd.as_deref(), long.title.as_deref(), long.turns), (Some("C:\\very\\long\\folder"), None, Some(2)));
        assert_eq!(long.modified_ms, 1_767_225_601_500);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn decodes_group_names() {
        assert_eq!(percent_decoded("C%3A%5CUsers%5CPC%5CTelegram%20Desktop"), "C:\\Users\\PC\\Telegram Desktop");
        assert_eq!(percent_decoded("C%3A%5Ca%2Bb%5C%C3%A2"), "C:\\a+b\\â");
        assert_eq!(percent_decoded("100%zz%4"), "100%zz%4");
    }
}
