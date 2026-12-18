//! `todo_write`: the agent's visible plan. The model sends the whole list each
//! time (same shape as Claude Code's TodoWrite); it is kept in the session's
//! metadata and shown by the GUI above the composer.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::state::AppState;

pub const MAX_ITEMS: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TodoItem {
    pub content: String,
    /// "pending", "in_progress" or "completed".
    pub status: String,
    /// Present-tense form shown while the item runs ("Running tests").
    #[serde(default, rename = "activeForm", skip_serializing_if = "String::is_empty")]
    pub active_form: String,
}

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "todo_write",
        "description": "Create and update the task list for the current work; the user sees it live. Use it for work with 3 or more steps or when the user gives several tasks: write the plan first, mark exactly one item in_progress before starting it, and mark each item completed as soon as it is done (not in batches). Each call replaces the whole list. Skip it for single, trivial requests.",
        "parameters": {
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The full, updated task list.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": { "type": "string", "minLength": 1, "description": "Imperative description, e.g. 'Run the tests'." },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] },
                            "activeForm": { "type": "string", "description": "Present continuous form shown while it runs, e.g. 'Running the tests'." }
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        }
    }})
}

/// Parses and checks the tool arguments.
pub fn parse(args: &Value) -> Result<Vec<TodoItem>, String> {
    let Some(arr) = args.get("todos").and_then(Value::as_array) else {
        return Err("missing 'todos' array".into());
    };
    if arr.len() > MAX_ITEMS {
        return Err(format!("at most {MAX_ITEMS} items"));
    }
    let mut out = Vec::new();
    for (i, v) in arr.iter().enumerate() {
        // Some models send plain strings.
        if let Some(s) = v.as_str() {
            out.push(TodoItem { content: s.trim().to_string(), status: "pending".into(), active_form: String::new() });
            continue;
        }
        let content = v.get("content").or_else(|| v.get("title")).or_else(|| v.get("task")).and_then(Value::as_str).unwrap_or("").trim().to_string();
        if content.is_empty() {
            return Err(format!("item {} has no 'content'", i + 1));
        }
        let status = match v.get("status").and_then(Value::as_str).unwrap_or("pending").to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "in_progress" | "active" | "doing" | "running" => "in_progress",
            "completed" | "done" | "complete" | "finished" => "completed",
            "pending" | "todo" | "not_started" | "" => "pending",
            other => return Err(format!("item {} has unknown status '{other}'", i + 1)),
        }
        .to_string();
        let active_form = v.get("activeForm").or_else(|| v.get("active_form")).and_then(Value::as_str).unwrap_or("").trim().to_string();
        out.push(TodoItem { content, status, active_form });
    }
    Ok(out)
}

/// The tool's reply to the model.
pub fn summary(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "The task list is cleared.".into();
    }
    let done = items.iter().filter(|t| t.status == "completed").count();
    let running: Vec<&str> = items.iter().filter(|t| t.status == "in_progress").map(|t| t.content.as_str()).collect();
    let mut s = format!("Task list updated: {done}/{} completed.", items.len());
    match running.len() {
        0 if done < items.len() => s.push_str(" Mark the next item in_progress before you start it."),
        0 => s.push_str(" All items are completed."),
        1 => s.push_str(&format!(" In progress: {}.", running[0])),
        _ => s.push_str(" Note: keep only one item in_progress at a time."),
    }
    s
}

pub fn read(state: &AppState, session_key: &str) -> Vec<TodoItem> {
    let meta = state.db.lock().unwrap().get_metadata(session_key);
    meta.get("todos").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

pub fn write(state: &AppState, session_key: &str, items: &[TodoItem]) {
    let db = state.db.lock().unwrap();
    let _ = db.update_metadata(session_key, |m| {
        if items.is_empty() {
            m.remove("todos");
        } else {
            m.insert("todos".into(), serde_json::to_value(items).unwrap_or(Value::Null));
        }
    });
}

/// The `todos` thread event the GUI draws the list from.
pub fn event(items: &[TodoItem]) -> Value {
    json!({ "event": "todos", "turn_phase": "activity", "todos": items })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_loose_shapes() {
        let items = parse(&json!({ "todos": [
            { "content": "Read code", "status": "completed" },
            { "content": "Fix bug", "status": "in-progress", "activeForm": "Fixing bug" },
            "Write tests"
        ]}))
        .unwrap();
        assert_eq!(items[1].status, "in_progress");
        assert_eq!(items[2].status, "pending");
        assert_eq!(summary(&items), "Task list updated: 1/3 completed. In progress: Fix bug.");
        assert!(parse(&json!({ "todos": [{ "status": "pending" }] })).is_err());
        assert!(parse(&json!({ "todos": [{ "content": "x", "status": "maybe" }] })).is_err());
    }
}
