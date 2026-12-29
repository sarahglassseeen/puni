//! Codex (`$CODEX_HOME`, else `~/.codex`): `sessions/YYYY/MM/DD/rollout-*.jsonl`
//! and `archived_sessions/rollout-*.jsonl`, one `{timestamp, type, payload}`
//! per line: `session_meta` (id, cwd, `source` …), `turn_context` (cwd,
//! model …, once per turn), `response_item` (what went to and came from the
//! model), `event_msg` (what the UI showed; `thread_rolled_back` takes turns
//! back) and `compacted` (a summary; the items before it stay in the file, so
//! a straight read still gives the whole conversation).
//!
//! Builds before about September 2025 wrote a bare meta line first (`{id,
//! timestamp, instructions, git}`, no cwd: that is in the first
//! `<environment_context>`), then bare response items, with
//! `{"record_type":"state"}` lines between. The TypeScript CLI before that
//! kept one JSON document per session, `sessions/rollout-<date>-<id>.json` =
//! `{session, items}`; [`messages`] and [`summary`] read it too.
//!
//! Not listed: a helper's rollout (`source: {"subagent": …}`) and a headless
//! run (`source: "exec"`, which is also how PUNI's `coding_agent` runs Codex).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use super::{clip, count_turns, first_subject, modified_ms, read_json, read_lines, strip_envelopes, subject, ForeignSession, Msg};

/// A rollout up to this size is read whole to list it.
const WHOLE_BYTES: u64 = 8 * 1024 * 1024;
/// Of a bigger one only this much of its head (in whole lines) is read, and
/// its turns are estimated from what the head holds.
const HEAD_BYTES: u64 = 1024 * 1024;

/// What a line of the legacy format can be (a bare response item, no `payload`).
const ITEM_TYPES: &[&str] = &[
    "message",
    "reasoning",
    "function_call",
    "function_call_output",
    "custom_tool_call",
    "custom_tool_call_output",
    "local_shell_call",
    "web_search_call",
    "ghost_snapshot",
    "compaction",
    "compaction_summary",
    "other",
];

/// Codex's own envelopes in user messages: a command run with `!`, the text
/// of a skill, the result of a review, a helper's report.
const OWN_TAGS: &[&str] = &["user_shell_command", "skill", "user_action", "subagent_notification"];

/// User messages Codex writes itself: the project's AGENTS.md (its
/// `<INSTRUCTIONS>` are in capitals) and the bridge after a compaction (new
/// and old wording).
const HARNESS_STARTS: &[&str] = &[
    "# AGENTS.md instructions",
    "Another language model started to solve this problem",
    "You were originally given instructions from a user over one or more turns",
];

fn kind(v: &Value) -> &str {
    v.get("type").and_then(Value::as_str).unwrap_or("")
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// The records of a rollout in order; the TypeScript CLI's `{session, items}`
/// document is opened into its items.
fn records(lines: &[Value]) -> Vec<&Value> {
    let mut out = Vec::with_capacity(lines.len());
    for v in lines {
        match (v.get("session"), v.get("items").and_then(Value::as_array)) {
            (Some(_), Some(items)) => out.extend(items.iter()),
            _ => out.push(v),
        }
    }
    out
}

/// The response item a record holds: the payload of a `response_item` line,
/// or the line itself in the legacy format.
fn item(v: &Value) -> Option<&Value> {
    match kind(v) {
        "response_item" => v.get("payload"),
        t if ITEM_TYPES.contains(&t) && v.get("payload").is_none() => Some(v),
        _ => None,
    }
}

/// The words of a message's or a result's content; a picture is `[image]`,
/// and the `<image name=…>` / `</image>` parts around one are left out.
fn parts_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut out: Vec<String> = Vec::new();
            for p in parts {
                if matches!(kind(p), "input_image" | "output_image" | "image") {
                    out.push("[image]".into());
                    continue;
                }
                let Some(t) = p.get("text").and_then(Value::as_str).or_else(|| p.as_str()) else { continue };
                let tt = t.trim();
                if tt == "</image>" || (tt.starts_with("<image") && tt.ends_with('>') && !tt.contains('\n')) {
                    continue;
                }
                out.push(t.to_string());
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

/// `text` without `<tag>…</tag>` blocks (`<tag attr=…>` too, never
/// `<tagged>`); one left open runs to the end.
fn strip_tag(text: &str, tag: &str) -> String {
    let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
    let mut s = text.to_string();
    let mut from = 0;
    while let Some(i) = s[from..].find(&open).map(|i| i + from) {
        let next = s[i + open.len()..].chars().next();
        if !matches!(next, Some('>' | ' ' | '\n' | '\r' | '\t')) {
            from = i + open.len();
            continue;
        }
        match s[i..].find(&close) {
            Some(end) => s.replace_range(i..i + end + close.len(), ""),
            None => s.truncate(i),
        }
    }
    s
}

/// What a person typed in a user message; "" for one Codex wrote itself
/// (instructions, the environment, a `!` command, a skill's text, a review's
/// result, the bridge after a compaction).
fn typed(text: &str) -> String {
    let t = text.trim_start();
    if HARNESS_STARTS.iter().any(|p| t.starts_with(p)) {
        return String::new();
    }
    let mut s = text.to_string();
    for tag in OWN_TAGS {
        s = strip_tag(&s, tag);
    }
    strip_envelopes(&s)
}

/// The exit code a newer shell tool writes above its output ("Exit code: 1",
/// "Process exited with code 1"), looked for only before its `Output:` line.
fn header_exit_code(text: &str) -> Option<i64> {
    for line in text.lines().take(6) {
        let l = line.trim();
        if l == "Output:" {
            break;
        }
        let num = l.strip_prefix("Exit code:").or_else(|| l.strip_prefix("Process exited with code"));
        if let Some(n) = num.and_then(|n| n.trim().parse::<i64>().ok()) {
            return Some(n);
        }
    }
    None
}

/// An output with the exit code of its metadata: "Error: exit code N" in
/// front when it is not 0.
fn with_exit_code(out: &str, meta: Option<&Value>) -> String {
    match meta.and_then(|m| m.get("exit_code")).and_then(Value::as_i64) {
        Some(code) if code != 0 && out.trim().is_empty() => format!("Error: exit code {code}"),
        Some(code) if code != 0 => format!("Error: exit code {code}\n{out}"),
        _ => out.to_string(),
    }
}

/// A result written as a string: plain text, or the older shell tool's JSON
/// `{"output": …, "metadata": {"exit_code": …}}` unwrapped.
fn shell_text(s: &str) -> String {
    if s.trim_start().starts_with('{') {
        if let Ok(Value::Object(o)) = serde_json::from_str::<Value>(s) {
            if let (Some(Value::String(out)), Some(meta @ Value::Object(_))) = (o.get("output"), o.get("metadata")) {
                return with_exit_code(out, Some(meta));
            }
        }
    }
    match header_exit_code(s) {
        Some(code) if code != 0 => format!("Error: {s}"),
        _ => s.to_string(),
    }
}

/// A tool's result as text, with "Error: " in front when it failed. Codex
/// writes a string, a list of content parts, or (some builds) an object.
fn output_text(output: Option<&Value>) -> String {
    match output {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => shell_text(s),
        Some(a @ Value::Array(_)) => parts_text(a),
        Some(Value::Object(o)) => {
            let body = match (o.get("content"), o.get("content_items"), o.get("output")) {
                (Some(Value::String(c)), _, _) => shell_text(c),
                (_, Some(items @ Value::Array(_)), _) => parts_text(items),
                (_, _, Some(Value::String(out))) => with_exit_code(out, o.get("metadata")),
                _ => Value::Object(o.clone()).to_string(),
            };
            if o.get("success").and_then(Value::as_bool) == Some(false) && !body.starts_with("Error: ") {
                format!("Error: {body}")
            } else {
                body
            }
        }
        Some(v) => v.to_string(),
    }
}

/// A web search the model ran on OpenAI's side: (arguments, a short result).
/// Codex keeps no output for it.
fn web_search(p: &Value) -> (String, String) {
    let action = p.get("action").cloned().unwrap_or(json!({}));
    let s = |k: &str| str_field(&action, k);
    let (args, what) = match action.get("type").and_then(Value::as_str).unwrap_or("search") {
        "open_page" => (json!({ "url": s("url") }), format!("Opened {}", s("url"))),
        "find_in_page" => (json!({ "url": s("url"), "pattern": s("pattern") }), format!("Looked for \"{}\" in {}", s("pattern"), s("url"))),
        "search" => {
            let mut q = s("query");
            if q.is_empty() {
                q = action.get("queries").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
            }
            let what = if q.is_empty() { "Searched the web".to_string() } else { format!("Searched the web for \"{q}\"") };
            (json!({ "query": q }), what)
        }
        _ => {
            let mut a = action.clone();
            if let Some(o) = a.as_object_mut() {
                o.remove("type");
            }
            (a, "Searched the web".to_string())
        }
    };
    let result = if p.get("status").and_then(Value::as_str) == Some("failed") {
        "Error: the web search failed".to_string()
    } else {
        format!("{what} (its results are not kept in Codex's transcript).")
    };
    (args.to_string(), result)
}

/// A call goes with the answer before it, or starts an answer of its own.
fn push_call(out: &mut Vec<Msg>, call: (String, String, String)) {
    match out.last_mut() {
        Some(m) if m.role == "assistant" => m.calls.push(call),
        _ => {
            let mut m = Msg::text("assistant", String::new());
            m.calls.push(call);
            out.push(m);
        }
    }
}

/// Takes back the last `n` turns a person started, with everything after
/// each (`thread_rolled_back`); more than there are takes back all of them.
fn drop_last_turns(out: &mut Vec<Msg>, n: usize) {
    if n == 0 {
        return;
    }
    let starts: Vec<usize> = out.iter().enumerate().filter(|(_, m)| m.role == "user").map(|(i, _)| i).collect();
    let cut = if starts.len() > n { starts[starts.len() - n] } else { starts.first().copied().unwrap_or(out.len()) };
    out.truncate(cut);
}

pub fn parse(lines: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut searches = 0usize;
    let mut clock = super::Clock::default();
    for v in records(lines) {
        clock.tick(&mut out, v);
        if kind(v) == "event_msg" {
            let p = v.get("payload").unwrap_or(&Value::Null);
            if kind(p) == "thread_rolled_back" {
                drop_last_turns(&mut out, p.get("num_turns").and_then(Value::as_u64).unwrap_or(0) as usize);
            }
            continue;
        }
        // `compacted`, `turn_context`, `session_meta`, legacy meta and state
        // lines hold no item.
        let Some(p) = item(v) else { continue };
        match kind(p) {
            "message" => {
                let text = parts_text(p.get("content").unwrap_or(&Value::Null));
                match p.get("role").and_then(Value::as_str) {
                    Some("user") => {
                        let text = typed(&text);
                        if !text.is_empty() {
                            out.push(Msg::text("user", text));
                        }
                    }
                    Some("assistant") if !text.trim().is_empty() => match out.last_mut() {
                        // Two answers in a row are one.
                        Some(m) if m.role == "assistant" && m.calls.is_empty() => {
                            if !m.content.is_empty() {
                                m.content.push_str("\n\n");
                            }
                            m.content.push_str(&text);
                        }
                        _ => out.push(Msg::text("assistant", text)),
                    },
                    // developer / system: Codex's own instructions.
                    _ => {}
                }
            }
            k @ ("function_call" | "custom_tool_call" | "local_shell_call") => {
                let id = ["call_id", "id"].iter().map(|key| str_field(p, key)).find(|s| !s.is_empty()).unwrap_or_default();
                let name = Some(str_field(p, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| if k == "local_shell_call" { "shell".into() } else { "tool".into() });
                let args = match k {
                    "function_call" => match p.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        None | Some(Value::Null) => "{}".into(),
                        Some(a) => a.to_string(),
                    },
                    "custom_tool_call" => json!({ "input": p.get("input").and_then(Value::as_str).unwrap_or("") }).to_string(),
                    _ => p.get("action").cloned().unwrap_or(json!({})).to_string(),
                };
                names.insert(id.clone(), name.clone());
                push_call(&mut out, (id, name, args));
            }
            "web_search_call" => {
                searches += 1;
                let id = Some(str_field(p, "id")).filter(|s| !s.is_empty()).unwrap_or_else(|| format!("codex_web_search_{searches}"));
                let (args, result) = web_search(p);
                push_call(&mut out, (id.clone(), "web_search".into(), args));
                out.push(Msg::tool(id, Some("web_search".into()), result));
            }
            "function_call_output" | "custom_tool_call_output" => {
                let id = str_field(p, "call_id");
                let body = output_text(p.get("output"));
                let name = names.get(&id).cloned();
                out.push(Msg::tool(id, name, clip(&body)));
            }
            // reasoning, ghost_snapshot, compaction …
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

/// The very old TypeScript CLI's one-document `.json` rollout.
fn old_document(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("json"))
}

/// The records of a rollout file: its JSON lines, or the old document.
fn lines_of(path: &Path) -> Vec<Value> {
    if old_document(path) {
        read_json(path).into_iter().collect()
    } else {
        read_lines(path, None)
    }
}

/// The messages of a rollout file, before `repair`: what `raw_messages`
/// should call, so the old `.json` documents are read as well.
pub fn messages(path: &Path) -> Vec<Msg> {
    parse(&lines_of(path))
}

/// The whole lines in a file's first `budget` bytes (a line that runs past
/// it is read to its end), and how many bytes that was.
fn head_lines(path: &Path, budget: u64) -> (Vec<Value>, u64) {
    let Ok(f) = fs::File::open(path) else { return (Vec::new(), 0) };
    let mut reader = BufReader::new(f);
    let (mut out, mut read, mut buf) = (Vec::new(), 0u64, Vec::new());
    while read < budget {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => read += n as u64,
        }
        let line = String::from_utf8_lossy(&buf);
        if let Ok(v) = serde_json::from_str::<Value>(line.trim().trim_start_matches('\u{feff}')) {
            out.push(v);
        }
    }
    (out, read)
}

/// What the start of a rollout tells about it.
#[derive(Debug, Default)]
struct Head {
    /// The session's own id (`session_meta.payload.id`): it stays when Codex
    /// moves the rollout into `archived_sessions/`.
    id: String,
    /// A helper's rollout or a headless run.
    hidden: bool,
    cwd: String,
    /// What was typed first, as the UI showed it.
    title: String,
}

fn hidden_source(source: Option<&Value>) -> bool {
    match source {
        Some(Value::String(s)) => {
            let s = s.to_ascii_lowercase();
            s == "exec" || s.starts_with("subagent") || s.starts_with("sub_agent")
        }
        Some(Value::Object(o)) => o.keys().any(|k| matches!(k.to_ascii_lowercase().as_str(), "subagent" | "sub_agent")),
        _ => false,
    }
}

/// The folder in an `<environment_context>`'s `<cwd>`.
fn env_cwd(text: &str) -> Option<String> {
    let block = text.split_once("<environment_context>")?.1;
    let block = block.split_once("</environment_context>").map(|(b, _)| b).unwrap_or(block);
    let cwd = block.split_once("<cwd>")?.1.split_once("</cwd>")?.0.trim();
    (!cwd.is_empty()).then(|| cwd.to_string())
}

/// The first `session_meta` (a forked rollout copies its parent's after its
/// own) says whose rollout it is and where it ran; else the first
/// `turn_context`, else the first `<environment_context>`, says where. The
/// title is the first `user_message` event: the typed text without envelopes.
fn head_info(lines: &[Value]) -> Head {
    let mut h = Head::default();
    let (mut meta_seen, mut turn_cwd, mut first_env_cwd) = (false, String::new(), String::new());
    for v in records(lines) {
        let p = v.get("payload").unwrap_or(&Value::Null);
        match kind(v) {
            "session_meta" if !meta_seen => {
                meta_seen = true;
                h.id = str_field(p, "id");
                h.hidden = hidden_source(p.get("source"));
                h.cwd = str_field(p, "cwd");
            }
            "turn_context" if turn_cwd.is_empty() => turn_cwd = str_field(p, "cwd"),
            "event_msg" if h.title.is_empty() && kind(p) == "user_message" => {
                // Older builds sent the instructions and the environment as
                // events too, marked with `kind`.
                if matches!(p.get("kind").and_then(Value::as_str), None | Some("plain")) {
                    h.title = subject(&typed(p.get("message").and_then(Value::as_str).unwrap_or("")));
                }
            }
            _ if first_env_cwd.is_empty() => {
                if let Some(i) = item(v).filter(|i| kind(i) == "message" && i.get("role").and_then(Value::as_str) == Some("user")) {
                    first_env_cwd = env_cwd(&parts_text(i.get("content").unwrap_or(&Value::Null))).unwrap_or_default();
                }
            }
            _ => {}
        }
    }
    if h.cwd.is_empty() {
        h.cwd = if turn_cwd.is_empty() { first_env_cwd } else { turn_cwd };
    }
    h
}

pub(super) fn summary(path: &Path) -> Option<ForeignSession> {
    summary_within(path, WHOLE_BYTES, HEAD_BYTES)
}

/// [`summary`] that reads a file up to `whole` bytes whole and of a bigger
/// one the first `head` bytes, estimating its turns from them.
fn summary_within(path: &Path, whole: u64, head: u64) -> Option<ForeignSession> {
    let size = fs::metadata(path).ok()?.len();
    let (mut lines, mut read) = if old_document(path) || size <= whole { (lines_of(path), size) } else { head_lines(path, head) };
    let h = head_info(&lines);
    if h.hidden {
        return None;
    }
    let mut msgs = parse(&lines);
    if read < size && count_turns(&msgs) == 0 {
        // Nothing worth counting in the head after all: the whole file decides.
        lines = lines_of(path);
        read = size;
        msgs = parse(&lines);
    }
    let mut turns = count_turns(&msgs);
    if read < size && turns > 0 {
        turns = ((turns as f64) * (size as f64) / (read.max(1) as f64)).round() as usize;
    }
    let title = if h.title.is_empty() { first_subject(&msgs) } else { h.title };
    // Known by its session id where it has one, so an archived rollout is the
    // same conversation (`sync_chat` finds it again there).
    let id = if h.id.is_empty() { path.to_string_lossy().to_string() } else { h.id };
    (turns > 0).then(|| ForeignSession { source: "codex", path: path.to_path_buf(), id, cwd: h.cwd, title, turns, modified_ms: modified_ms(path) })
}

#[cfg(test)]
mod tests {
    use super::super::{repair, NO_RESULT};
    use super::*;
    use std::path::PathBuf;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn scratch() -> Scratch {
        let dir = std::env::temp_dir().join(format!("puni-codex-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
    fn write_lines(path: &Path, lines: &[Value]) {
        let text: String = lines.iter().map(|v| format!("{v}\n")).collect();
        fs::write(path, text).unwrap();
    }

    fn meta(source: Value, cwd: &str) -> Value {
        json!({"timestamp":"2025-10-01T09:00:00.000Z","type":"session_meta","payload":{"id":"0199a","timestamp":"2025-10-01T09:00:00.000Z","cwd":cwd,"originator":"codex_cli_rs","cli_version":"0.50.0","source":source,"model_provider":"openai"}})
    }
    fn ri(payload: Value) -> Value {
        json!({"timestamp":"2025-10-01T09:00:01.000Z","type":"response_item","payload":payload})
    }
    fn user(text: &str) -> Value {
        ri(json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]}))
    }
    fn assistant(text: &str) -> Value {
        ri(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}))
    }
    fn call(id: &str, name: &str, args: Value) -> Value {
        ri(json!({"type":"function_call","name":name,"arguments":args.to_string(),"call_id":id}))
    }
    fn output(id: &str, out: Value) -> Value {
        ri(json!({"type":"function_call_output","call_id":id,"output":out}))
    }
    fn event(payload: Value) -> Value {
        json!({"timestamp":"2025-10-01T09:00:01.000Z","type":"event_msg","payload":payload})
    }
    fn shell_json(out: &str, code: i64) -> Value {
        json!(json!({"output": out, "metadata": {"exit_code": code, "duration_seconds": 0.5}}).to_string())
    }
    fn texts(m: &[Msg]) -> Vec<(&str, &str)> {
        m.iter().map(|x| (x.role.as_str(), x.content.as_str())).collect()
    }

    #[test]
    fn typed_prompts_are_kept_and_codex_own_messages_dropped() {
        let lines = vec![
            meta(json!("cli"), "C:\\repo"),
            ri(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"<permissions instructions>sandboxed</permissions instructions>"}]})),
            user("# AGENTS.md instructions for C:\\repo\n\n<INSTRUCTIONS>\nbe brief\n</INSTRUCTIONS>"),
            user("<environment_context>\n  <cwd>C:\\repo</cwd>\n  <shell>powershell</shell>\n</environment_context>"),
            json!({"type":"turn_context","payload":{"cwd":"C:\\repo","model":"gpt-5-codex","effort":"medium"}}),
            event(json!({"type":"user_message","message":"fix the parser","images":["data:image/png;base64,AAAA"]})),
            ri(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"fix the parser"},{"type":"input_text","text":"<image name=[Image #1]>"},{"type":"input_image","image_url":"data:image/png;base64,AAAA"},{"type":"input_text","text":"</image>"}]})),
            ri(json!({"type":"reasoning","summary":[{"type":"summary_text","text":"thinking it over"}],"encrypted_content":"gAAA"})),
            event(json!({"type":"agent_reasoning","text":"thinking it over"})),
            assistant("Fixed."),
            event(json!({"type":"agent_message","message":"Fixed."})),
            event(json!({"type":"token_count","info":null})),
            user("<user_shell_command>\n<command>\ngit status\n</command>\n<result>\nclean\n</result>\n</user_shell_command>"),
            user("<skill>\n<name>review</name>\n<path>C:\\skills\\review\\SKILL.md</path>\nsteps\n</skill>"),
            json!({"type":"compacted","payload":{"message":"what was done so far","replacement_history":[]}}),
            user("Another language model started to solve this problem and produced a summary of its thinking process. Here is the summary: …"),
            user("<user_action>\n<context>review</context>\n<results>none</results>\n</user_action>"),
            user("<turn_aborted>\nThe user interrupted.\n</turn_aborted>"),
            user("now add a test"),
            ri(json!({"type":"ghost_snapshot","ghost_commit":{"id":"abc"}})),
            assistant("Added."),
            assistant("All done."),
        ];
        let m = repair(parse(&lines));
        assert_eq!(texts(&m), [("user", "fix the parser\n[image]"), ("assistant", "Fixed."), ("user", "now add a test"), ("assistant", "Added.\n\nAll done.")]);
        assert_eq!(typed("<skills>are listed</skills> go"), "<skills>are listed</skills> go");
    }

    #[test]
    fn calls_get_their_results_and_failures_are_marked() {
        let lines = vec![
            meta(json!("vscode"), "C:\\repo"),
            user("run the tests"),
            assistant("Running."),
            call("c1", "shell", json!({"command":["cargo","test"]})),
            output("c1", shell_json("ok\n", 0)),
            call("c2", "shell", json!({"command":["cargo","test","-p","x"]})),
            output("c2", shell_json("test failed\n", 101)),
            call("c3", "shell_command", json!({"command":"ls missing"})),
            output("c3", json!("Exit code: 2\nWall time: 0.1 seconds\nOutput:\nnot found")),
            call("c4", "view_image", json!({"path":"a.png"})),
            output("c4", json!([{"type":"input_text","text":"a.png"},{"type":"input_image","image_url":"data:image/png;base64,AAAA"}])),
            ri(json!({"type":"custom_tool_call","status":"completed","call_id":"c5","name":"apply_patch","input":"*** Begin Patch\n*** End Patch"})),
            ri(json!({"type":"custom_tool_call_output","call_id":"c5","output":json!({"output":"Success. Updated the following files:\nM a.rs\n","metadata":{"exit_code":0,"duration_seconds":0.0}}).to_string()})),
            ri(json!({"type":"web_search_call","status":"completed","action":{"type":"search","query":"egui panels"}})),
            ri(json!({"type":"local_shell_call","call_id":"c6","status":"completed","action":{"type":"exec","command":["dir"]}})),
            call("c7", "mcp__docs__search", json!({"q":"x"})),
            output("c8", json!("an orphan")),
            assistant("Two tests fail."),
        ];
        let m = repair(parse(&lines));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "assistant", "tool", "assistant", "tool", "assistant", "tool", "assistant", "tool", "assistant", "tool", "assistant", "tool", "tool", "assistant"]);
        assert_eq!((m[1].content.as_str(), m[1].calls[0].2.as_str()), ("Running.", r#"{"command":["cargo","test"]}"#));
        assert_eq!((m[2].content.as_str(), m[2].name.as_deref()), ("ok\n", Some("shell")));
        assert_eq!(m[4].content, "Error: exit code 101\ntest failed\n");
        assert!(m[6].content.starts_with("Error: Exit code: 2"));
        assert_eq!(m[8].content, "a.png\n[image]");
        assert_eq!(m[9].calls[0].2, r#"{"input":"*** Begin Patch\n*** End Patch"}"#);
        assert!(m[10].content.starts_with("Success. Updated"));
        assert_eq!((m[11].calls[0].1.as_str(), m[11].calls[0].2.as_str()), ("web_search", r#"{"query":"egui panels"}"#));
        assert!(m[12].content.starts_with("Searched the web for \"egui panels\"") && m[12].call_id == Some(m[11].calls[0].0.clone()));
        assert_eq!((m[13].calls[0].1.as_str(), m[13].calls[1].1.as_str()), ("shell", "mcp__docs__search"));
        assert!(m[13].calls[0].2.contains("dir"));
        // Calls without a result keep a placeholder.
        assert_eq!((m[14].content.as_str(), m[15].content.as_str()), (NO_RESULT, NO_RESULT));
        assert_eq!(m[16].content, "Two tests fail.");
        // Results in object form.
        assert_eq!(output_text(Some(&json!({"content":"denied","success":false}))), "Error: denied");
        assert_eq!(output_text(Some(&json!("Chunk ID: 1\nWall time: 0.2 seconds\nProcess exited with code 0\nOutput:\nfine"))), "Chunk ID: 1\nWall time: 0.2 seconds\nProcess exited with code 0\nOutput:\nfine");
        assert_eq!(output_text(Some(&json!("{\"output\":\"\",\"metadata\":{\"exit_code\":1}}"))), "Error: exit code 1");
        // JSON that a tool returned is not taken for the shell's wrapper.
        assert_eq!(output_text(Some(&json!("{\"output\":\"x\"}"))), "{\"output\":\"x\"}");
    }

    #[test]
    fn a_rollback_takes_back_the_last_turns() {
        let mut lines = vec![
            meta(json!("cli"), "C:\\repo"),
            user("first"),
            assistant("one"),
            user("second"),
            call("c1", "shell", json!({"command":["ls"]})),
            output("c1", json!("a.rs")),
            assistant("two"),
            event(json!({"type":"thread_rolled_back","num_turns":1})),
            user("second, done better"),
            assistant("three"),
        ];
        let m = repair(parse(&lines));
        assert_eq!(texts(&m), [("user", "first"), ("assistant", "one"), ("user", "second, done better"), ("assistant", "three")]);
        // More turns than there are: all of them go.
        lines.extend([event(json!({"type":"thread_rolled_back","num_turns":5})), user("fresh"), assistant("four")]);
        assert_eq!(texts(&repair(parse(&lines))), [("user", "fresh"), ("assistant", "four")]);
    }

    #[test]
    fn helpers_and_headless_runs_are_not_listed() {
        let dir = scratch();
        let body = |source: Value| vec![meta(source, "C:\\repo"), user("do it"), assistant("Done.")];
        for (name, source, listed) in [
            ("cli", json!("cli"), true),
            ("vscode", json!("vscode"), true),
            ("review", json!({"subagent":"review"}), false),
            ("spawn", json!({"subagent":{"thread_spawn":{"parent_thread_id":"p","depth":1}}}), false),
            ("exec", json!("exec"), false),
        ] {
            let path = dir.0.join(format!("rollout-2025-10-01T09-00-00-{name}.jsonl"));
            write_lines(&path, &body(source));
            assert_eq!(summary(&path).is_some(), listed, "{name}");
        }
        // A forked rollout carries its parent's meta after its own: the first counts.
        let path = dir.0.join("rollout-fork.jsonl");
        write_lines(&path, &[meta(json!("cli"), "C:\\repo"), meta(json!({"subagent":"review"}), "C:\\repo"), user("do it"), assistant("Done.")]);
        assert!(summary(&path).is_some());
    }

    #[test]
    fn listing_reads_cwd_title_turns_and_time() {
        let dir = scratch();
        let path = dir.0.join("rollout-2025-10-01T09-00-00-0199a.jsonl");
        let mut first = meta(json!("cli"), "");
        first["payload"].as_object_mut().unwrap().remove("cwd");
        write_lines(
            &path,
            &[
                first,
                json!({"type":"turn_context","payload":{"cwd":"C:\\work","model":"gpt-5-codex"}}),
                user("<environment_context>\n  <cwd>C:\\elsewhere</cwd>\n</environment_context>"),
                event(json!({"type":"user_message","message":"<environment_context>x</environment_context>","kind":"environment_context"})),
                event(json!({"type":"user_message","message":"Fix the login page","images":["data:…"]})),
                ri(json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"},{"type":"input_text","text":"Fix the login page"}]})),
                assistant("Fixed it."),
                user("thanks"),
            ],
        );
        let s = summary(&path).unwrap();
        assert_eq!((s.source, s.cwd.as_str(), s.title.as_str(), s.turns), ("codex", "C:\\work", "Fix the login page", 3));
        // Known by its session id: an archived rollout is the same conversation.
        assert_eq!(s.id, "0199a");
        assert!(s.modified_ms > 0);
        // A rollout with nothing typed is not a conversation.
        let empty = dir.0.join("rollout-empty.jsonl");
        write_lines(&empty, &[meta(json!("cli"), "C:\\repo"), user("<environment_context>\n<cwd>C:\\repo</cwd>\n</environment_context>")]);
        assert!(summary(&empty).is_none());
    }

    #[test]
    fn legacy_lines_are_read() {
        let dir = scratch();
        let path = dir.0.join("rollout-2025-08-01T10-00-00-0198.jsonl");
        write_lines(
            &path,
            &[
                json!({"id":"0198","timestamp":"2025-08-01T10:00:00Z","instructions":null,"git":{"branch":"main"}}),
                json!({"record_type":"state"}),
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>D:\\old</cwd>\n  <approval_policy>on-request</approval_policy>\n</environment_context>"}]}),
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hello there"}]}),
                json!({"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"c1"}),
                json!({"type":"function_call_output","call_id":"c1","output":"{\"output\":\"a\",\"metadata\":{\"exit_code\":1,\"duration_seconds\":0.1}}"}),
                json!({"record_type":"state"}),
                json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hi."}]}),
            ],
        );
        let s = summary(&path).unwrap();
        assert_eq!((s.cwd.as_str(), s.title.as_str(), s.turns), ("D:\\old", "hello there", 2));
        let m = repair(messages(&path));
        assert_eq!(texts(&m), [("user", "hello there"), ("assistant", ""), ("tool", "Error: exit code 1\na"), ("assistant", "Hi.")]);
    }

    #[test]
    fn the_typescript_cli_document_is_read() {
        let dir = scratch();
        let path = dir.0.join("rollout-2025-04-20-abc.json");
        let doc = json!({"session":{"id":"abc","timestamp":"2025-04-20T10:00:00Z","instructions":""},"items":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"old cli prompt"}]},
            {"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"c1"},
            {"type":"function_call_output","call_id":"c1","output":"{\"output\":\"a.ts\",\"metadata\":{\"exit_code\":0}}"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Listed."}]}
        ]});
        fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        let m = repair(messages(&path));
        assert_eq!(texts(&m), [("user", "old cli prompt"), ("assistant", ""), ("tool", "a.ts"), ("assistant", "Listed.")]);
        let s = summary(&path).unwrap();
        assert_eq!((s.title.as_str(), s.turns, s.cwd.as_str()), ("old cli prompt", 2, ""));
    }

    #[test]
    fn a_big_rollout_is_listed_from_its_head() {
        let dir = scratch();
        let path = dir.0.join("rollout-big.jsonl");
        let mut lines = vec![meta(json!("cli"), "C:\\big"), event(json!({"type":"user_message","message":"start the big job"}))];
        let filler = "x".repeat(2000);
        for i in 0..60 {
            lines.push(user(&format!("step {i}")));
            lines.push(call(&format!("c{i}"), "shell", json!({"command":["build"]})));
            lines.push(output(&format!("c{i}"), shell_json(&filler, 0)));
            lines.push(assistant(&format!("done {i}")));
        }
        write_lines(&path, &lines);
        let exact = summary_within(&path, u64::MAX, 0).unwrap();
        assert_eq!(exact.turns, 120);
        let size = fs::metadata(&path).unwrap().len();
        let est = summary_within(&path, size / 4, size / 4).unwrap();
        assert!((100..=140).contains(&est.turns), "estimated {}", est.turns);
        assert_eq!((est.cwd.as_str(), est.title.as_str()), ("C:\\big", "start the big job"));
        // A first line longer than the head budget is still read whole.
        let (head, read) = head_lines(&path, 10);
        assert_eq!((head.len(), kind(&head[0])), (1, "session_meta"));
        assert!(read > 10);
        // A helper's big rollout is still recognised from its head.
        let sub = dir.0.join("rollout-big-sub.jsonl");
        lines[0] = meta(json!({"subagent":"review"}), "C:\\big");
        write_lines(&sub, &lines);
        assert!(summary_within(&sub, 1000, 1000).is_none());
    }
}
