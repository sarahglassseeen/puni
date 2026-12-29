//! The message format of pi (`@mariozechner/pi-coding-agent`): `user`,
//! `assistant` (text, thinking and `toolCall` parts) and `toolResult`
//! messages. pi writes them into a session file of its own, a tree of entries
//! (`~/.pi/agent/sessions/<folder>/<time>_<id>.jsonl`); MiniMax Agent runs pi
//! inside and keeps the same messages, one per line, in
//! `~/.minimax/v2/sessions/<y>/<m>/<d>/<time>-session_<id>/messages.jsonl`.

use serde_json::Value;
use std::collections::HashMap;

use super::{clip, strip_envelopes, Msg};

/// The text parts of a pi `content` (a string or a list of parts).
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter(|p| p.get("type").and_then(Value::as_str) == Some("text")).filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

/// `text[start..end]` with the offsets counted in UTF-16 units, as JavaScript does.
fn utf16_slice(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let (s, e) = (start.min(units.len()), end.min(units.len()));
    if s >= e {
        return String::new();
    }
    String::from_utf16_lossy(&units[s..e])
}

/// What a person typed, out of a pi user message. MiniMax wraps it in harness
/// text and marks the typed part with `canonicalTextRange`; an empty range is
/// a message the harness wrote (a background task finished …).
pub(super) fn user_text(m: &Value) -> String {
    let text = text_of(m.get("content").unwrap_or(&Value::Null));
    if let Some(r) = m.get("canonicalTextRange") {
        let start = r.get("startOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let end = r.get("endOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        return utf16_slice(&text, start, end).trim().to_string();
    }
    let t = strip_envelopes(&pi_envelopes(&text));
    for tag in ["background-task-finished", "agent-context", "attachments"] {
        if t.starts_with(&format!("<{tag}")) {
            return String::new();
        }
    }
    t
}

/// pi's own wrappers: a skill it ran (`<skill name=… location=…>body</skill>
/// args`) reads as `/skill:name args`; files given on its command line
/// (`<file name=…>…</file>`) and its notes about pictures are left out.
fn pi_envelopes(text: &str) -> String {
    let mut s = text.to_string();
    if let Some(rest) = s.strip_prefix("<skill name=\"") {
        if let (Some((name, _)), Some(end)) = (rest.split_once('"'), s.find("</skill>")) {
            let args = s[end + "</skill>".len()..].trim().to_string();
            return format!("/skill:{name} {args}").trim().to_string();
        }
    }
    while let Some(start) = s.find("<file name=\"") {
        match s[start..].find("</file>") {
            Some(end) => s.replace_range(start..start + end + "</file>".len(), ""),
            None => break,
        }
    }
    let kept: Vec<&str> = s.split("\n\n").filter(|p| !(p.starts_with("[Image: ") || p.starts_with("[Image converted ") || p.starts_with("[Image omitted"))).collect();
    kept.join("\n\n")
}

/// Turns pi messages, in order, into imported messages.
pub(super) fn parse_messages<'a>(messages: impl IntoIterator<Item = &'a Value>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut clock = super::Clock::default();
    for m in messages {
        clock.tick(&mut out, m);
        match m.get("role").and_then(Value::as_str) {
            Some("user") => {
                let text = user_text(m);
                if !text.is_empty() {
                    out.push(Msg::text("user", text));
                }
            }
            Some("assistant") => {
                // A failed call is retried by pi (its results, if any, are
                // dropped by `repair` with it); a stopped one keeps its words.
                let stop = m.get("stopReason").and_then(Value::as_str).unwrap_or("");
                if stop == "error" {
                    continue;
                }
                let mut msg = Msg::text("assistant", String::new());
                match m.get("content") {
                    Some(Value::String(s)) => msg.content = s.clone(),
                    Some(Value::Array(parts)) => {
                        for p in parts {
                            match p.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    let t = p.get("text").and_then(Value::as_str).unwrap_or("");
                                    if !t.trim().is_empty() {
                                        if !msg.content.is_empty() {
                                            msg.content.push_str("\n\n");
                                        }
                                        msg.content.push_str(t.trim_end());
                                    }
                                }
                                Some("toolCall") if stop != "aborted" => {
                                    let id = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                    let name = p.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
                                    let args = match p.get("arguments") {
                                        Some(Value::String(s)) => s.clone(),
                                        Some(v) => v.to_string(),
                                        None => "{}".into(),
                                    };
                                    names.insert(id.clone(), name.clone());
                                    msg.calls.push((id, name, args));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if msg.content.trim().is_empty() && msg.calls.is_empty() {
                    continue;
                }
                out.push(msg);
            }
            Some("toolResult") => {
                let id = m.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_string();
                let name = m.get("toolName").and_then(Value::as_str).map(str::to_string).or_else(|| names.get(&id).cloned());
                let mut body = text_of(m.get("content").unwrap_or(&Value::Null));
                if m.get("isError").and_then(Value::as_bool) == Some(true) {
                    body = format!("Error: {body}");
                }
                out.push(Msg::tool(id, name, clip(&body)));
            }
            // A command the person ran with `!` in pi.
            Some("bashExecution") => {
                let cmd = m.get("command").and_then(Value::as_str).unwrap_or("");
                if !cmd.trim().is_empty() && m.get("excludeFromContext").and_then(Value::as_bool) != Some(true) {
                    let output = m.get("output").and_then(Value::as_str).unwrap_or("");
                    out.push(Msg::text("user", format!("Ran `{cmd}`:\n```\n{}\n```", clip(output.trim_end()))));
                }
            }
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

// ---------------------------------------------------------------------------
// pi's own session files: a header, then a tree of entries.

/// The working folder written in the session's header.
pub(super) fn session_cwd(lines: &[Value]) -> String {
    lines.iter().find(|v| v.get("type").and_then(Value::as_str) == Some("session")).and_then(|v| v.get("cwd")).and_then(Value::as_str).unwrap_or("").to_string()
}

/// The name given to the session (`/name`): the latest `session_info` wins,
/// an empty one clears it.
pub(super) fn session_name(lines: &[Value]) -> String {
    let mut name = String::new();
    for v in lines.iter().filter(|v| v.get("type").and_then(Value::as_str) == Some("session_info")) {
        name = v.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    }
    name
}

/// The entries of the branch the session ended on: from the last entry back
/// to the root, by `parentId` (a file without ids is read as it is).
pub(super) fn active_branch(lines: &[Value]) -> Vec<&Value> {
    let entries: Vec<&Value> = lines.iter().filter(|v| v.get("type").and_then(Value::as_str) != Some("session")).collect();
    let by_id: HashMap<&str, &Value> = entries.iter().filter_map(|v| v.get("id").and_then(Value::as_str).map(|id| (id, *v))).collect();
    let Some(last) = entries.iter().rev().find(|v| v.get("id").and_then(Value::as_str).is_some()) else {
        return entries;
    };
    let mut path = vec![*last];
    let mut cur = *last;
    while let Some(parent) = cur.get("parentId").and_then(Value::as_str) {
        match by_id.get(parent) {
            Some(p) if path.len() <= entries.len() => {
                path.push(*p);
                cur = p;
            }
            _ => break,
        }
    }
    path.reverse();
    path
}

pub fn parse_pi(lines: &[Value]) -> Vec<Msg> {
    let branch = active_branch(lines);
    parse_messages(branch.iter().filter(|e| e.get("type").and_then(Value::as_str) == Some("message")).filter_map(|e| e.get("message")))
}

/// MiniMax: one `{message_id, turn_id, message}` per line.
pub fn parse_minimax(lines: &[Value]) -> Vec<Msg> {
    parse_messages(lines.iter().filter_map(|l| l.get("message")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn minimax_takes_the_typed_range_and_skips_harness_messages() {
        let typed = "sửa lỗi đi";
        let prefix = "<system-reminder>\nsessionId: x\n</system-reminder>\n";
        let start = prefix.encode_utf16().count();
        let end = start + typed.encode_utf16().count();
        let lines: Vec<Value> = [
            json!({"message_id":"1","turn_id":"t","message":{"role":"user","content":[{"type":"text","text":format!("{prefix}{typed}")}],"canonicalTextRange":{"startOffset":start,"endOffset":end}}}),
            json!({"message_id":"2","turn_id":"t","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Đang xem."},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}}]}}),
            json!({"message_id":"3","turn_id":"t","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"a.rs"}],"isError":false}}),
            json!({"message_id":"4","turn_id":"t","message":{"role":"custom","customType":"x","content":""}}),
            json!({"message_id":"5","turn_id":"t","message":{"role":"user","content":[{"type":"text","text":"<background-task-finished>done</background-task-finished>"}],"canonicalTextRange":{"startOffset":60,"endOffset":60}}}),
            json!({"message_id":"6","turn_id":"t","message":{"role":"assistant","content":[{"type":"text","text":"Xong."}]}}),
        ]
        .into();
        let m = super::super::repair(parse_minimax(&lines));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
        assert_eq!(m[0].content, typed);
        assert_eq!(m[1].calls[0].2, r#"{"command":"ls"}"#);
        assert_eq!(m[2].name.as_deref(), Some("bash"));
    }

    #[test]
    fn pi_follows_the_branch_it_ended_on() {
        let lines: Vec<Value> = [
            json!({"type":"session","version":3,"id":"s","cwd":"C:\\p"}),
            json!({"type":"model_change","id":"a","parentId":null}),
            json!({"type":"message","id":"b","parentId":"a","message":{"role":"user","content":"first try"}}),
            json!({"type":"message","id":"c","parentId":"b","message":{"role":"assistant","content":[{"type":"text","text":"old answer"}]}}),
            json!({"type":"message","id":"d","parentId":"a","message":{"role":"user","content":[{"type":"text","text":"second try"}]}}),
            json!({"type":"message","id":"e","parentId":"d","message":{"role":"assistant","content":[{"type":"text","text":"new answer"}]}}),
        ]
        .into();
        assert_eq!(session_cwd(&lines), "C:\\p");
        let m = parse_pi(&lines);
        let texts: Vec<&str> = m.iter().map(|x| x.content.as_str()).collect();
        assert_eq!(texts, ["second try", "new answer"]);
    }
}
