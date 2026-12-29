//! Aizen (`~/.aizen/sessions/<slug>.json`): one JSON document per chat,
//! `{version, meta: {project_root, model, created, updated}, messages}`, the
//! messages in OpenAI's chat format. What a person typed carries
//! `aizen_user_turn_id` (version 3); the other `user` messages are notes of
//! Aizen's own harness (`[harness]`, `[continue]`, `[todo-poke]`, `[verify]` …).
//! The desktop app's files (version 1) keep only text, tool results as
//! `[Recorded tool result: name] …` lines.

use serde_json::Value;
use std::collections::HashMap;

use super::{clip, strip_envelopes, Msg};

/// What a person typed: Aizen appends a `[Desktop environment: …]` paragraph.
fn typed(text: &str) -> String {
    let t = match text.find("\n\n[Desktop environment:") {
        Some(i) => &text[..i],
        None => text,
    };
    strip_envelopes(t)
}

fn harness_note(text: &str) -> bool {
    let t = text.trim_start();
    ["[harness]", "[continue]", "[todo-poke]", "[verify]", "[claims]", "[review]", "Multiple checks fired on your"].iter().any(|p| t.starts_with(p))
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str).or_else(|| p.as_str())).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

pub fn parse(doc: &Value) -> Vec<Msg> {
    let empty = Vec::new();
    let messages = doc.get("messages").and_then(Value::as_array).unwrap_or(&empty);
    let marked = messages.iter().any(|m| m.get("aizen_user_turn_id").is_some());
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut recorded = 0usize;
    let mut clock = super::Clock::default();
    for m in messages {
        clock.tick(&mut out, m);
        let content = m.get("content").unwrap_or(&Value::Null);
        match m.get("role").and_then(Value::as_str) {
            Some("user") => {
                if marked && m.get("aizen_user_turn_id").is_none() {
                    continue;
                }
                let text = text_of(content);
                if harness_note(&text) {
                    continue;
                }
                let text = typed(&text);
                if !text.is_empty() {
                    out.push(Msg::text("user", text));
                }
            }
            Some("assistant") => {
                let text = text_of(content);
                // The desktop app: a tool's result written as a line of text.
                if let Some(rest) = text.strip_prefix("[Recorded tool result: ") {
                    if let Some((name, result)) = rest.split_once(']') {
                        recorded += 1;
                        let id = format!("aizen_recorded_{recorded}");
                        let mut call = Msg::text("assistant", String::new());
                        call.calls.push((id.clone(), name.trim().to_string(), "{}".into()));
                        out.push(call);
                        out.push(Msg::tool(id, Some(name.trim().to_string()), clip(result.trim())));
                        continue;
                    }
                }
                let mut msg = Msg::text("assistant", text.trim().to_string());
                for c in m.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    let id = c.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let name = c.pointer("/function/name").and_then(Value::as_str).unwrap_or("tool").to_string();
                    let args = match c.pointer("/function/arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => "{}".into(),
                    };
                    names.insert(id.clone(), name.clone());
                    msg.calls.push((id, name, args));
                }
                if !msg.content.is_empty() || !msg.calls.is_empty() {
                    out.push(msg);
                }
            }
            Some("tool") => {
                let id = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("").to_string();
                let name = m.get("name").and_then(Value::as_str).map(str::to_string).or_else(|| names.get(&id).cloned());
                out.push(Msg::tool(id, name, clip(&text_of(content))));
            }
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

/// The project folder of a chat.
pub fn cwd(doc: &Value) -> String {
    doc.pointer("/meta/project_root").and_then(Value::as_str).unwrap_or("").trim_start_matches(r"\\?\").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_typed_prompts_and_drops_harness_notes() {
        let doc = json!({"version":3,"meta":{"project_root":"C:\\p"},"messages":[
            {"role":"system","content":"You are aizen"},
            {"role":"user","content":"fix it\n\n[Desktop environment: for web app tasks …]","aizen_user_turn_id":"u1"},
            {"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"shell_run","arguments":"{\"command\":\"ls\"}"}}]},
            {"role":"tool","tool_call_id":"c1","content":"a.rs"},
            {"role":"user","content":"[harness] Context budget: ~35K"},
            {"role":"assistant","content":"Fixed."}
        ]});
        let m = super::super::repair(parse(&doc));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
        assert_eq!(m[0].content, "fix it");
        assert_eq!(m[2].name.as_deref(), Some("shell_run"));
        assert_eq!(cwd(&doc), "C:\\p");
    }

    #[test]
    fn desktop_files_turn_recorded_results_into_steps() {
        let doc = json!({"version":1,"meta":{"project_root":"C:\\A"},"messages":[
            {"role":"user","content":"find pages"},
            {"role":"assistant","content":"[Recorded tool result: web_search] no results · 15.0s"},
            {"role":"assistant","content":"Nothing found."}
        ]});
        let m = super::super::repair(parse(&doc));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
        assert_eq!(m[1].calls[0].1, "web_search");
        assert_eq!(m[2].content, "no results · 15.0s");
    }
}
