//! WorkBuddy (`~/.workbuddy-ai/projects/<folder>/<session>.jsonl`) and
//! CodeBuddy CLI (`$CODEBUDDY_CONFIG_DIR`, else `~/.codebuddy`, `projects/…`):
//! the same format. WorkBuddy runs CodeBuddy inside, and both write OpenAI
//! Agents-SDK items, one per line, in the order they happened: `message`
//! (user, assistant, system), `function_call`, `function_call_result`,
//! `reasoning`, and items of their own (`session-meta`, `ai-title`,
//! `custom-title`, `file-history-snapshot`, `resend-fork-notice` …). WorkBuddy
//! also keeps its chats in `workbuddy.db` (table `sessions`: folder, title,
//! deleted …), which the listing reads.
//!
//! What a person typed is the `<user_query>` of a user message; the rest of it
//! is harness context (`<system-reminder data-role="…">`, which carries
//! attributes, so [`super::strip_envelopes`] does not see it). Messages the
//! harness wrote are left out: `isMeta` (task notifications, "continue"),
//! compaction (`isSummary`, `isCompacted`, `isCompactInternal`, agent
//! `compact`), `skipRun` (error banners, hook notes), teammates' messages and
//! "Interrupted by user". A helper's transcript lives in
//! `<session>/subagents/` and is never listed.
//!
//! Editing a message and sending it again writes a `resend-fork-notice`: the
//! conversation goes on from before the edited message, and what was said from
//! it on is dropped. The items are read in file order (a walk up `parentId`
//! loses the calls of a response that reasoning items stand between); the
//! `parentId` of the next user message only tells whether the fork took: when
//! it lies in the old branch (a resend after an error that WorkBuddy did not
//! roll back), the old branch stays, as WorkBuddy shows it.

use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{clip, content_text, count_turns, first_subject, read_lines, subject, typed_text, Candidate, Msg};

/// What WorkBuddy's own database says about a session.
#[derive(Debug, Clone, Default)]
struct Row {
    cwd: String,
    title: String,
    /// Deleted, hidden, or the run of a scheduled automation.
    hidden: bool,
}

/// What a transcript says about itself, once read.
#[derive(Debug, Clone, Default, PartialEq)]
struct Info {
    cwd: String,
    title: String,
    turns: usize,
}

/// Transcripts read in this process (to import, sync or list them): their
/// (modified, size) when read and what they said, so listing one that the
/// sync pass has just read needs no second reading.
type Seen = HashMap<PathBuf, ((i64, u64), Info)>;
static READ: Mutex<Option<Seen>> = Mutex::new(None);

/// The assistant message CodeBuddy writes when the person stops a reply.
const INTERRUPTED: &str = "Interrupted by user";

/// The folder of `which`.
fn root_of(base: &Path, which: &str) -> Option<PathBuf> {
    let workbuddy = base.join(".workbuddy-ai");
    match which {
        "workbuddy" => Some(workbuddy),
        "codebuddy" => {
            let dir = super::env_dir("CODEBUDDY_CONFIG_DIR").unwrap_or_else(|| base.join(".codebuddy"));
            // WorkBuddy hands its own folder to the CodeBuddy it runs: never list it twice.
            (super::norm(&dir.to_string_lossy()) != super::norm(&workbuddy.to_string_lossy())).then_some(dir)
        }
        _ => None,
    }
}

/// Conversations of `which` ("workbuddy" or "codebuddy"), newest first.
pub(super) fn list(base: &Path, which: &'static str) -> Vec<Candidate> {
    root_of(base, which).map(|root| list_in(&root, which)).unwrap_or_default()
}

/// The transcripts under `<root>/projects`, with what the database and the
/// transcripts read before already know. Nothing is parsed here but the first
/// lines of a transcript nobody knows the folder of.
fn list_in(root: &Path, which: &'static str) -> Vec<Candidate> {
    let rows = db_rows(root);
    let mut out = Vec::new();
    for dir in super::subdirs(&root.join("projects")) {
        for path in super::files_in(&dir, "jsonl") {
            let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            // A helper's transcript in the layout of older versions.
            if stem.starts_with("agent-") {
                continue;
            }
            let row = rows.get(&stem);
            if row.is_some_and(|r| r.hidden) {
                continue;
            }
            let mut c = Candidate::file(which, path);
            if let Some(info) = known(&c.path) {
                c.cwd = Some(info.cwd);
                c.title = Some(info.title);
                c.turns = Some(info.turns);
            }
            if let Some(r) = row {
                if !r.cwd.is_empty() {
                    c.cwd = Some(r.cwd.clone());
                }
                if !r.title.is_empty() {
                    c.title = Some(r.title.clone());
                }
            }
            if c.cwd.is_none() {
                c.cwd = head_cwd(&c.path);
            }
            out.push(c);
        }
    }
    out
}

/// WorkBuddy's `sessions` table (`workbuddy.db`), read only.
fn db_rows(root: &Path) -> HashMap<String, Row> {
    let mut out = HashMap::new();
    let Some(conn) = super::open_db(&root.join("workbuddy.db")) else { return out };
    // Newer columns first; an older table has fewer.
    const QUERIES: [&str; 2] = [
        "SELECT id, coalesce(cwd,''), coalesce(custom_title,''), coalesce(title,''), \
         (deleted_at IS NOT NULL OR coalesce(is_background_automation,0) <> 0 OR coalesce(visibility,'') = 'hidden') FROM sessions",
        "SELECT id, coalesce(cwd,''), '', coalesce(title,''), 0 FROM sessions",
    ];
    for sql in QUERIES {
        let Ok(mut stmt) = conn.prepare(sql) else { continue };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?))) else {
            continue;
        };
        for (id, cwd, custom, title, hidden) in rows.flatten() {
            let title = [custom, title].iter().map(|t| title_of(t)).find(|t| !t.is_empty()).unwrap_or_default();
            out.insert(id, Row { cwd: cwd.trim().to_string(), title, hidden: hidden != 0 });
        }
        break;
    }
    out
}

/// What a transcript said when it was last read, if it has not changed since.
fn known(path: &Path) -> Option<Info> {
    let now = super::stamp(path);
    let read = READ.lock().unwrap_or_else(|p| p.into_inner());
    read.as_ref()?.get(path).filter(|(at, _)| *at == now).map(|(_, info)| info.clone())
}

fn remember(path: &Path, at: (i64, u64), info: Info) {
    let mut read = READ.lock().unwrap_or_else(|p| p.into_inner());
    read.get_or_insert_with(HashMap::new).insert(path.to_path_buf(), (at, info));
}

/// The folder a transcript was recorded in, from its first lines.
fn head_cwd(path: &Path) -> Option<String> {
    read_lines(path, Some(64 * 1024)).iter().find_map(|v| v.get("cwd").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()).map(str::to_string))
}

/// A listed transcript as a conversation: the database's folder and title
/// first, the rest from the transcript (read now if it was not read before).
/// Unlike the listing's generic fallback, a session without a database row
/// gets the title the transcript gave itself, not its first prompt.
pub(super) fn summary(c: &Candidate) -> Option<super::ForeignSession> {
    let info = known(&c.path).unwrap_or_else(|| {
        let at = super::stamp(&c.path);
        let (_, info) = read(&read_lines(&c.path, None));
        remember(&c.path, at, info.clone());
        info
    });
    let title = c.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or(info.title);
    let cwd = c.cwd.clone().filter(|d| !d.trim().is_empty()).unwrap_or(info.cwd);
    (info.turns > 0).then(|| super::ForeignSession { source: c.source, path: c.path.clone(), id: c.path.to_string_lossy().to_string(), cwd, title, turns: info.turns, modified_ms: c.modified_ms })
}

/// The messages of one conversation, as written (before `repair`).
pub(super) fn messages(path: &Path, _id: &str) -> Vec<Msg> {
    // The stamp before reading: a file that grows meanwhile is read again next time.
    let at = super::stamp(path);
    let (msgs, info) = read(&read_lines(path, None));
    remember(path, at, info);
    msgs
}

/// A title as a listing shows it: its first line, never a placeholder.
fn title_of(text: &str) -> String {
    let s = subject(text);
    if matches!(s.as_str(), "(No content)" | "/compact") || s.starts_with("<image_local_path>") {
        return String::new();
    }
    s
}

/// The titles a transcript was given, the latest of each kind.
#[derive(Default)]
struct Titles {
    custom: String,
    generated: String,
    topic: String,
}

impl Titles {
    /// Notes a `custom-title`, `ai-title` or `topic` item.
    fn note(&mut self, item: &Value) {
        let (slot, key) = match item.get("type").and_then(Value::as_str) {
            Some("custom-title") => (&mut self.custom, "customTitle"),
            Some("ai-title") => (&mut self.generated, "aiTitle"),
            Some("topic") => (&mut self.topic, "topic"),
            _ => return,
        };
        let t = title_of(item.get(key).and_then(Value::as_str).unwrap_or(""));
        if !t.is_empty() {
            *slot = t;
        }
    }

    /// The one shown, as CodeBuddy picks it: the name the person gave, else
    /// the generated one, else the topic.
    fn best(self) -> String {
        [self.custom, self.generated, self.topic].into_iter().find(|t| !t.is_empty()).unwrap_or_default()
    }
}

/// Whether a JSON field is set the way JavaScript reads it (`!!x`).
fn flag(v: &Value, key: &str) -> bool {
    match v.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(_) => true,
    }
}

/// A user message the harness wrote (CodeBuddy's `isInjectedUserItem`, plus compaction).
fn injected(pd: &Value) -> bool {
    ["isMeta", "isCompactInternal", "isSummary", "isCompacted", "skipRun"].iter().any(|k| flag(pd, k)) || pd.pointer("/teammateMessage/from").is_some_and(Value::is_string)
}

/// Where `<tag` opens an element (with or without attributes).
fn find_open(s: &str, tag: &str) -> Option<usize> {
    let pat = format!("<{tag}");
    let mut from = 0;
    while let Some(i) = s[from..].find(&pat) {
        let at = from + i;
        match s[at + pat.len()..].chars().next() {
            Some(c) if c == '>' || c == '/' || c.is_whitespace() => return Some(at),
            _ => from = at + pat.len(),
        }
    }
    None
}

/// The text without `<tag …>…</tag>` elements; one left open ends the text.
fn drop_elements(text: &str, tag: &str) -> String {
    let close = format!("</{tag}>");
    let mut s = text.to_string();
    while let Some(start) = find_open(&s, tag) {
        match s[start..].find(&close) {
            Some(end) => s.replace_range(start..start + end + close.len(), ""),
            None => {
                s.truncate(start);
                break;
            }
        }
    }
    s
}

/// The `<user_query>` blocks of a user message, those inside a
/// `<system-reminder>` (the harness may name the tag) not counted.
fn queries(text: &str) -> Vec<String> {
    const OPEN: &str = "<user_query>";
    const CLOSE: &str = "</user_query>";
    const REMINDER_END: &str = "</system-reminder>";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(q) = rest.find(OPEN) {
        if let Some(r) = find_open(rest, "system-reminder").filter(|r| *r < q) {
            match rest[r..].find(REMINDER_END) {
                Some(end) => rest = &rest[r + end + REMINDER_END.len()..],
                None => break,
            }
            continue;
        }
        let body = &rest[q + OPEN.len()..];
        let (inner, after) = match body.find(CLOSE) {
            Some(end) => (&body[..end], &body[end + CLOSE.len()..]),
            None => (body, ""),
        };
        if !inner.trim().is_empty() {
            out.push(inner.trim().to_string());
        }
        rest = after;
    }
    out
}

/// What a person typed in a user message: its `<user_query>` blocks (else the
/// text without harness envelopes), and a line for each picture attached.
fn user_text(content: &Value) -> String {
    let mut texts: Vec<&str> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    match content {
        Value::String(s) => texts.push(s),
        Value::Array(parts) => {
            for p in parts {
                match p.get("type").and_then(Value::as_str) {
                    Some("input_text" | "text") => texts.extend(p.get("text").and_then(Value::as_str)),
                    Some("image_blob_ref" | "input_image" | "image") => {
                        let name = ["original_filename", "filename", "name"].iter().find_map(|k| p.get(*k).and_then(Value::as_str)).map(str::trim).filter(|n| !n.is_empty());
                        images.push(match name {
                            Some(n) => format!("[image: {n}]"),
                            None => "[image]".to_string(),
                        });
                    }
                    None => texts.extend(p.as_str()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let joined = texts.join("\n");
    let found = queries(&joined);
    let mut typed = if found.is_empty() {
        let mut s = joined;
        for tag in ["system-reminder", "image_local_path"] {
            s = drop_elements(&s, tag);
        }
        typed_text(&s)
    } else {
        found.join("\n\n")
    };
    for image in images {
        if !typed.is_empty() {
            typed.push('\n');
        }
        typed.push_str(&image);
    }
    typed
}

/// The first non-empty string field of `keys`.
fn str_of(v: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty())).unwrap_or("").to_string()
}

/// A tool's result, `Error: …` when it failed (`status: incomplete`, or an
/// error the tool reported).
fn result_text(v: &Value, pd: &Value) -> String {
    let mut body = match v.get("output") {
        Some(Value::String(s)) => s.clone(),
        Some(o @ Value::Object(_)) => o.get("text").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| content_text(o.get("content").unwrap_or(&Value::Null))),
        Some(parts @ Value::Array(_)) => content_text(parts),
        _ => String::new(),
    };
    let error = pd.pointer("/toolResult/error").filter(|e| !matches!(e, Value::Null | Value::Bool(false)) && e.as_str().is_none_or(|s| !s.trim().is_empty()));
    if v.get("status").and_then(Value::as_str) == Some("incomplete") || error.is_some() {
        if body.trim().is_empty() {
            body = error.map(|e| e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string())).unwrap_or_default();
        }
        body = format!("Error: {body}");
    }
    body
}

/// The messages of a transcript, in file order, and what it says about itself.
fn read(lines: &[Value]) -> (Vec<Msg>, Info) {
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    // For each user message: how many messages came before it, and its line.
    let mut user_at: HashMap<String, (usize, usize)> = HashMap::new();
    // Edits waiting for the next user message: (messages to keep, line of the
    // edited message, line of the notice).
    let mut pending: Vec<(usize, usize, usize)> = Vec::new();
    // Whether a call belongs to the last assistant message (the same response).
    let mut open = false;
    let mut cwd = String::new();
    let mut titles = Titles::default();
    let mut clock = super::Clock::default();
    for (i, v) in lines.iter().enumerate() {
        clock.tick(&mut out, v);
        if cwd.is_empty() {
            if let Some(c) = v.get("cwd").and_then(Value::as_str) {
                cwd = c.trim().to_string();
            }
        }
        let pd = v.get("providerData").unwrap_or(&Value::Null);
        // A helper's records, and the compaction agent's.
        if flag(v, "isSidechain") || flag(pd, "isSidechain") || pd.get("agent").and_then(Value::as_str) == Some("compact") {
            continue;
        }
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(if v.get("role").is_some() { "message" } else { "" });
        match kind {
            "message" => match v.get("role").and_then(Value::as_str) {
                Some("user") => {
                    open = false;
                    // The message sent after an edit tells whether the fork took.
                    let parent = v.get("parentId").and_then(Value::as_str);
                    for (keep, from, notice) in pending.drain(..) {
                        let continues_old = parent.is_some_and(|p| lines[from..notice].iter().any(|r| r.get("id").and_then(Value::as_str) == Some(p)));
                        if !continues_old {
                            out.truncate(keep);
                        }
                    }
                    if let Some(id) = v.get("id").and_then(Value::as_str) {
                        user_at.entry(id.to_string()).or_insert((out.len(), i));
                    }
                    if injected(pd) {
                        continue;
                    }
                    let text = user_text(v.get("content").unwrap_or(&Value::Null));
                    // A message sent again right after an error is said once.
                    if text.is_empty() || out.last().is_some_and(|m| m.role == "user" && m.content == text) {
                        continue;
                    }
                    out.push(Msg::text("user", text));
                }
                Some("assistant") => {
                    open = false;
                    if flag(pd, "skipRun") || flag(pd, "error") || flag(pd, "contentFilterNotice") {
                        continue;
                    }
                    let text = content_text(v.get("content").unwrap_or(&Value::Null));
                    let text = text.trim();
                    if text.is_empty() || text == INTERRUPTED {
                        continue;
                    }
                    out.push(Msg::text("assistant", text.to_string()));
                    open = true;
                }
                // Session separators (`/clear`) and other notes of the harness.
                _ => {}
            },
            "function_call" => {
                let id = str_of(v, &["callId", "call_id", "id"]);
                let name = Some(str_of(v, &["name"])).filter(|n| !n.is_empty()).unwrap_or_else(|| "tool".into());
                let args = match v.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    None | Some(Value::Null) => "{}".into(),
                    Some(a) => a.to_string(),
                };
                names.insert(id.clone(), name.clone());
                match out.last_mut() {
                    Some(m) if open && m.role == "assistant" => m.calls.push((id, name, args)),
                    _ => {
                        let mut m = Msg::text("assistant", String::new());
                        m.calls.push((id, name, args));
                        out.push(m);
                    }
                }
                open = true;
            }
            "function_call_result" | "function_call_output" => {
                open = false;
                let id = str_of(v, &["callId", "call_id"]);
                let name = Some(str_of(v, &["name"])).filter(|n| !n.is_empty()).or_else(|| names.get(&id).cloned());
                out.push(Msg::tool(id, name, clip(&result_text(v, pd))));
            }
            "resend-fork-notice" => {
                open = false;
                if let Some(&(keep, from)) = v.get("editedUserItemId").and_then(Value::as_str).and_then(|e| user_at.get(e)) {
                    pending.push((keep, from, i));
                }
            }
            "custom-title" | "ai-title" | "topic" => titles.note(v),
            // Resuming writes the titles known so far into the session's meta.
            "session-meta" => {
                for item in v.get("meta").and_then(|m| m.get("codebuddy.ai/sessionTitle")).and_then(Value::as_array).into_iter().flatten() {
                    titles.note(item);
                }
            }
            _ => {}
        }
    }
    clock.done(&mut out);
    // An edit nothing was sent after yet: the conversation stands before the edited message.
    for (keep, _, _) in pending {
        out.truncate(keep);
    }
    let title = Some(titles.best()).filter(|t| !t.is_empty()).unwrap_or_else(|| first_subject(&out));
    let info = Info { cwd, title, turns: count_turns(&out) };
    (out, info)
}

#[cfg(test)]
mod tests {
    use super::super::repair;
    use super::*;
    use serde_json::json;

    fn roles(m: &[Msg]) -> Vec<&str> {
        m.iter().map(|x| x.role.as_str()).collect()
    }

    fn user(id: &str, parent: &str, text: &str) -> Value {
        json!({"type":"message","role":"user","id":id,"parentId":parent,"cwd":"C:\\p","content":[{"type":"input_text","text":format!("<system-reminder data-role=\"user-context\"><current_time>now</current_time></system-reminder>\n<user_query>{text}</user_query>")}],"providerData":{"agent":"cli","startsNewUserRequest":true}})
    }

    fn answer(id: &str, parent: &str, text: &str) -> Value {
        json!({"type":"message","role":"assistant","id":id,"parentId":parent,"status":"completed","content":[{"type":"output_text","text":text}],"providerData":{"agent":"cli"}})
    }

    fn failed(id: &str, parent: &str) -> Value {
        json!({"type":"message","role":"assistant","id":id,"parentId":parent,"status":"incomplete","content":[{"type":"output_text","text":"429 usage exceeds"}],"providerData":{"agent":"cli","skipRun":true,"error":{"message":"429"}}})
    }

    fn edit(id: &str, parent: &str, edited: &str) -> Value {
        json!({"type":"resend-fork-notice","id":id,"parentId":parent,"editedUserItemId":edited,"providerData":{"skipRun":true,"resendForkNotice":true}})
    }

    fn call(id: &str, parent: &str, call_id: &str) -> Value {
        json!({"type":"function_call","id":id,"parentId":parent,"callId":call_id,"name":"Bash","arguments":"{\"command\":\"ls\"}","providerData":{"agent":"cli"}})
    }

    fn result(id: &str, parent: &str, call_id: &str, text: &str) -> Value {
        json!({"type":"function_call_result","id":id,"parentId":parent,"callId":call_id,"name":"Bash","status":"completed","output":{"type":"text","text":text},"providerData":{"agent":"cli","toolResult":{"content":text}}})
    }

    #[test]
    fn typed_text_is_kept_and_harness_text_dropped() {
        let lines: Vec<Value> = [
            json!({"type":"session-meta","id":"m0","sessionId":"s","meta":{"codebuddy.ai/hostKind":"desktop","codebuddy.ai/sessionTitle":[{"type":"ai-title","aiTitle":"Older title","id":"t0"}]}}),
            json!({"type":"message","role":"user","id":"u1","cwd":"C:\\p","content":[{"type":"input_text","text":"<system-reminder data-role=\"user-context\"><user_info>OS</user_info> The request is in <user_query> tags.</system-reminder>\n<system-reminder data-role=\"additional-data\"><current_time>now</current_time></system-reminder>\n<user_query>fix the parser</user_query>"}],"providerData":{"agent":"cli","startsNewUserRequest":true}}),
            json!({"type":"reasoning","id":"r1","parentId":"u1","rawContent":[{"type":"reasoning_text","text":"thinking"}],"content":[]}),
            answer("r1", "u1", "Looking."),
            json!({"type":"file-history-snapshot","id":"f1","snapshot":{},"isSnapshotUpdate":false}),
            call("r1", "u1", "c1"),
            result("o1", "r1", "c1", "a.rs"),
            json!({"type":"message","role":"user","id":"u2","parentId":"o1","content":[{"type":"input_text","text":"<task-notification><task-id>x</task-id></task-notification>"}],"providerData":{"isMeta":true}}),
            json!({"type":"message","role":"user","id":"u3","parentId":"u2","content":[{"type":"input_text","text":"<user_query>continue the task</user_query>"}],"providerData":{"isMeta":true,"startsNewUserRequest":true}}),
            json!({"type":"message","role":"user","id":"u4","logicalParentId":"u3","content":[{"type":"input_text","text":"<conversation_history_summary>long</conversation_history_summary>"}],"providerData":{"isSummary":true,"isCompacted":true,"isCompactInternal":true,"compactType":"emergency-auto"}}),
            json!({"type":"message","role":"user","id":"u5","logicalParentId":"u4","content":[{"type":"input_text","text":"Please continue with the conversation based on the summarized context above"}],"providerData":{"isCompactInternal":true}}),
            failed("e1", "u5"),
            answer("i1", "u5", INTERRUPTED),
            json!({"type":"message","role":"user","id":"u6","parentId":"i1","content":[
                {"type":"input_text","text":"<system-reminder data-role=\"user-context\">ctx</system-reminder><user_query>and this picture</user_query>"},
                {"type":"image_blob_ref","blob_id":"b","mime":"image/png","size":3,"blob_path":"C:\\b","original_filename":"shot.png"},
                {"type":"input_text","text":"<image_local_path>C:\\Users\\x\\shot.png</image_local_path>"}
            ],"providerData":{"agent":"cli"}}),
            answer("a2", "u6", "Done."),
            json!({"type":"ai-title","aiTitle":"Parser fix","sessionId":"s","cwd":"C:\\p","timestamp":1}),
        ]
        .into();
        let (raw, info) = read(&lines);
        let m = repair(raw);
        assert_eq!(roles(&m), ["user", "assistant", "tool", "user", "assistant"]);
        assert_eq!(m[0].content, "fix the parser");
        assert_eq!(m[1].content, "Looking.");
        assert_eq!(m[1].calls, vec![("c1".to_string(), "Bash".to_string(), r#"{"command":"ls"}"#.to_string())]);
        assert_eq!((m[2].call_id.as_deref(), m[2].name.as_deref(), m[2].content.as_str()), (Some("c1"), Some("Bash"), "a.rs"));
        assert_eq!(m[3].content, "and this picture\n[image: shot.png]");
        assert_eq!(m[4].content, "Done.");
        assert_eq!(info, Info { cwd: "C:\\p".into(), title: "Parser fix".into(), turns: 4 });
        // A message without `<user_query>` (CodeBuddy CLI) loses only the envelopes.
        let plain = json!([{"type":"input_text","text":"<system-reminder>x</system-reminder>\nrename it"}]);
        assert_eq!(user_text(&plain), "rename it");
        assert_eq!(user_text(&json!("<command-name>/review</command-name><command-args>src</command-args>")), "/review src");
    }

    #[test]
    fn calls_of_a_response_join_and_failures_are_errors() {
        let lines: Vec<Value> = [
            user("u1", "", "check the build"),
            json!({"type":"reasoning","id":"r1","parentId":"u1","rawContent":[]}),
            call("r1", "u1", "c1"),
            json!({"type":"reasoning","id":"r1b","parentId":"u1","rawContent":[]}),
            call("r1", "u1", "c2"),
            call("r1", "u1", "c3"),
            json!({"type":"function_call_result","id":"o1","parentId":"r1","callId":"c1","name":"Bash","status":"incomplete","output":{"type":"text","text":"timed out"},"providerData":{"toolResult":{"content":"","error":"timed out"}}}),
            json!({"type":"function_call_result","id":"o2","parentId":"o1","callId":"c2","name":"Read","status":"completed","output":{"type":"text","text":""},"providerData":{"toolResult":{"content":"","error":"File not found"}}}),
            // c3 has no result.
            call("r2", "o2", "c4"),
            json!({"type":"function_call_result","id":"o4","parentId":"r2","callId":"c4","name":"TaskOutput","status":"completed","output":[{"type":"input_text","text":"part one"},{"type":"input_text","text":"part two"}],"providerData":{}}),
            answer("a3", "o4", "Built."),
        ]
        .into();
        let (raw, _) = read(&lines);
        let m = repair(raw);
        assert_eq!(roles(&m), ["user", "assistant", "tool", "tool", "tool", "assistant", "tool", "assistant"]);
        let ids: Vec<&str> = m[1].calls.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(ids, ["c1", "c2", "c3"]);
        assert_eq!(m[2].content, "Error: timed out");
        assert_eq!(m[3].content, "Error: File not found");
        assert_eq!((m[4].call_id.as_deref(), m[4].content.as_str()), (Some("c3"), super::super::NO_RESULT));
        assert_eq!(m[6].content, "part one\npart two");
        assert_eq!(m[7].content, "Built.");
    }

    #[test]
    fn helpers_and_teammates_are_left_out() {
        let lines: Vec<Value> = [
            user("u1", "", "plan it"),
            json!({"type":"message","role":"assistant","id":"x1","isSidechain":true,"content":[{"type":"output_text","text":"helper says"}],"providerData":{"agent":"cli"}}),
            json!({"type":"message","role":"user","id":"x2","content":[{"type":"input_text","text":"<user_query>from a teammate</user_query>"}],"providerData":{"teammateMessage":{"from":"researcher"}}}),
            json!({"type":"message","role":"assistant","id":"x3","content":[{"type":"output_text","text":"<summary>s</summary>"}],"providerData":{"agent":"compact"}}),
            json!({"type":"message","role":"system","id":"session-separator-1","content":"cleared","providerData":{"isSessionSeparator":true}}),
            answer("a1", "u1", "Planned."),
        ]
        .into();
        let (raw, info) = read(&lines);
        let texts: Vec<&str> = raw.iter().map(|x| x.content.as_str()).collect();
        assert_eq!(texts, ["plan it", "Planned."]);
        assert_eq!(info.title, "plan it");
    }

    #[test]
    fn an_edit_drops_the_old_branch_unless_the_resend_continues_it() {
        let texts = |lines: Vec<Value>| -> Vec<String> { repair(read(&lines).0).into_iter().map(|m| m.content).collect() };
        // The fork took: the next message starts from where the edited one did.
        let took = vec![
            user("u1", "", "one"),
            answer("a1", "u1", "first"),
            user("u2", "a1", "two"),
            call("r2", "u2", "c1"),
            result("o2", "r2", "c1", "x"),
            failed("e2", "o2"),
            edit("n1", "a1", "u2"),
            user("u3", "a1", "two, better"),
            answer("a3", "u3", "second"),
        ];
        assert_eq!(texts(took), ["one", "first", "two, better", "second"]);
        // A resend that WorkBuddy hung after the error: the old branch stays.
        let kept = vec![
            user("u1", "", "one"),
            answer("a1", "u1", "first"),
            user("u2", "a1", "two"),
            answer("a2", "u2", "working"),
            call("a2", "u2", "c1"),
            result("o2", "a2", "c1", "x"),
            failed("e2", "o2"),
            edit("n1", "a1", "u2"),
            user("u3", "e2", "two"),
            answer("a3", "u3", "second"),
        ];
        assert_eq!(texts(kept), ["one", "first", "two", "working", "x", "two", "second"]);
        // The same, right after the error: the message is said once.
        let once = vec![user("u1", "", "one"), answer("a1", "u1", "first"), user("u2", "a1", "two"), failed("e2", "u2"), edit("n1", "a1", "u2"), user("u3", "e2", "two"), answer("a3", "u3", "second")];
        assert_eq!(texts(once), ["one", "first", "two", "second"]);
        // An edit nothing was sent after yet.
        let open = vec![user("u1", "", "one"), answer("a1", "u1", "first"), user("u2", "a1", "two"), answer("a2", "u2", "second"), edit("n1", "a1", "u2")];
        assert_eq!(texts(open), ["one", "first"]);
    }

    /// The transcripts on this computer, as counts only (no words of them),
    /// listed twice (the second time from what the first read):
    /// `cargo test -p punibot-core --lib workbuddy_on_this_pc -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn workbuddy_on_this_pc() {
        for source in ["workbuddy", "codebuddy"] {
            let t = std::time::Instant::now();
            let list = super::super::list_from(None, Some(source), 1000);
            let first = t.elapsed();
            let t = std::time::Instant::now();
            let again = super::super::list_from(None, Some(source), 1000);
            println!("== {source}: {} conversations, listed in {first:?}, again in {:?}", list.len(), t.elapsed());
            assert_eq!(list.len(), again.len());
            for s in &list {
                let m = super::super::messages(s);
                let errors = m.iter().filter(|x| x.role == "tool" && x.content.starts_with("Error: ")).count();
                let images = m.iter().filter(|x| x.role == "user" && x.content.contains("[image")).count();
                let same_user_twice = m.windows(2).filter(|w| w[0].role == "user" && w[1].role == "user").count();
                println!(
                    "   turns {:>4} | messages {:>5} | starts with user: {} | cwd set: {} | title chars {:>3} | failed results {errors:>3} | with pictures {images} | two user messages in a row {same_user_twice}",
                    s.turns,
                    m.len(),
                    m.first().is_some_and(|x| x.role == "user"),
                    !s.cwd.is_empty(),
                    s.title.chars().count()
                );
            }
        }
    }

    /// A folder in %TEMP% removed when dropped.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_lines(path: &Path, lines: &[Value]) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn listing_uses_the_database_and_what_was_read() {
        let dir = Scratch(std::env::temp_dir().join(format!("puni-workbuddy-{}", uuid::Uuid::new_v4().simple())));
        let root = dir.0.join(".workbuddy-ai");
        let folder = root.join("projects").join("c-proj");
        std::fs::create_dir_all(&folder).unwrap();
        let session = |id: &str, cwd: &str, title: Option<&str>| {
            let mut lines = vec![json!({"type":"session-meta","id":"m","sessionId":id,"meta":{}}), {
                let mut u = user("u1", "", "hello there\nsecond line");
                u["cwd"] = json!(cwd);
                u
            }];
            lines.push(answer("a1", "u1", "Hi."));
            if let Some(t) = title {
                lines.push(json!({"type":"ai-title","aiTitle":t,"sessionId":id}));
            }
            write_lines(&folder.join(format!("{id}.jsonl")), &lines);
        };
        session("s1", "C:\\from-file", None);
        session("s2", "C:\\gone", None);
        session("s3", "C:\\no-row", Some("Named by the model"));
        session("agent-x1", "C:\\helper", None);
        std::fs::write(folder.join("s1.file-rollback.ndjson"), "{}\n").unwrap();
        {
            let db = rusqlite::Connection::open(root.join("workbuddy.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, title TEXT, custom_title TEXT, deleted_at INTEGER, is_background_automation INTEGER, visibility TEXT);
                 INSERT INTO sessions VALUES ('s1', 'C:\\proj', 'first line of the prompt\nmore of it', NULL, NULL, NULL, NULL);
                 INSERT INTO sessions VALUES ('s2', 'C:\\proj', 'deleted chat', NULL, 1793505097051, 0, NULL);",
            )
            .unwrap();
        }
        let find = |list: &[Candidate], id: &str| -> Option<(Option<String>, Option<String>, Option<usize>)> {
            list.iter().find(|c| c.path.file_stem().is_some_and(|s| s == id)).map(|c| (c.cwd.clone(), c.title.clone(), c.turns))
        };
        let list = list_in(&root, "workbuddy");
        assert_eq!(list.len(), 2, "s1 and s3: s2 is deleted, agent-x1 is a helper's");
        assert!(list.iter().all(|c| c.source == "workbuddy" && c.id.is_empty() && c.modified_ms > 0));
        assert_eq!(find(&list, "s1"), Some((Some("C:\\proj".into()), Some("first line of the prompt".into()), None)));
        // No row: the folder from the first lines, the rest once read.
        assert_eq!(find(&list, "s3"), Some((Some("C:\\no-row".into()), None, None)));
        assert_eq!(messages(&folder.join("s1.jsonl"), "").len(), 2);
        assert_eq!(messages(&folder.join("s3.jsonl"), "").len(), 2);
        let list = list_in(&root, "workbuddy");
        assert_eq!(find(&list, "s1"), Some((Some("C:\\proj".into()), Some("first line of the prompt".into()), Some(2))));
        assert_eq!(find(&list, "s3"), Some((Some("C:\\no-row".into()), Some("Named by the model".into()), Some(2))));
        // A transcript that changed is read again.
        let path = folder.join("s3.jsonl");
        let mut lines = read_lines(&path, None);
        lines.push(user("u2", "a1", "more"));
        write_lines(&path, &lines);
        assert_eq!(find(&list_in(&root, "workbuddy"), "s3").map(|c| c.2), Some(None));
        assert_eq!(root_of(&dir.0, "workbuddy"), Some(root.clone()));
    }
}
