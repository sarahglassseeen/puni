//! What models get wrong in a tool call, put right before it runs: the name of
//! another CLI's tool (`Bash`, `Read`, `str_replace`), broken JSON, argument
//! names (`file_path`, `old_string`) and types ("5" for 5, a list sent as a
//! string). What cannot be repaired gets an answer that says what to send.
//!
//! A call cut off in the middle (output limit) is never run: half a file would
//! be written.

use serde_json::{json, Map, Value};

use crate::coding::command_risk::Dialect;

/// A call ready to run.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    /// The tool's real name.
    pub name: String,
    pub args: Value,
    /// Why it must not run; the text is the tool result.
    pub error: Option<String>,
}

// ------------------------------------------------------------- tolerant JSON

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Good(Value),
    /// Was not valid JSON, but could be read.
    Mended(Value),
    /// The text ends in the middle.
    CutOff,
    Broken(String),
}

/// Reads tool arguments, however badly written. What can be read in two ways is
/// `Broken`: a text that ended at a quote inside of it would be written into a
/// file as a stump, and of two calls run together one would be lost.
pub fn parse_args(raw: &str) -> Parsed {
    parse(raw, true)
}

/// The same for an answer, where chatter may stand behind the object.
pub fn parse_loosely(raw: &str) -> Parsed {
    parse(raw, false)
}

fn parse(raw: &str, strict: bool) -> Parsed {
    let t = raw.trim().trim_start_matches('\u{feff}');
    if t.is_empty() || t == "null" || t == "\"\"" {
        return Parsed::Good(json!({}));
    }
    match serde_json::from_str::<Value>(t) {
        // Encoded twice.
        Ok(Value::String(inner)) => {
            return match parse(&inner, strict) {
                Parsed::Good(v) => Parsed::Mended(v),
                other => other,
            }
        }
        Ok(v) => return Parsed::Good(v),
        Err(_) => {}
    }
    // Fences and chatter around the object.
    let from = t.find(['{', '[']).unwrap_or(0);
    let mut p = Lenient { chars: t[from..].chars().collect(), at: 0, cut: false, depth: 0, quotes: false, odd: false };
    match p.value(None) {
        // (With quotes in its texts it may only seem to be cut: its last bracket is there.)
        _ if p.cut && !(strict && p.quotes && t.ends_with(['}', ']'])) => Parsed::CutOff,
        Some(v) if !p.cut && (v.is_object() || v.is_array()) && (!strict || !p.odd && p.is_at_end()) => Parsed::Mended(v),
        _ => Parsed::Broken(serde_json::from_str::<Value>(t).err().map(|e| e.to_string()).unwrap_or_default()),
    }
}

/// Brackets inside brackets that are still read: every level takes some of the
/// stack, and a model stuck on `[` writes thousands.
const MAX_DEPTH: usize = 100;

/// Recursive descent over almost-JSON: single quotes, bare keys, trailing
/// commas, comments, `True`/`None`, raw line breaks and wrong escapes in
/// strings. Notes when the text ended too early.
struct Lenient {
    chars: Vec<char>,
    at: usize,
    cut: bool,
    depth: usize,
    /// A text has quotes in it that should have been escaped ...
    quotes: bool,
    /// ... and one of them has no other half: the text may go on behind it.
    odd: bool,
}

impl Lenient {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn space(&mut self) {
        loop {
            while self.peek().is_some_and(char::is_whitespace) {
                self.at += 1;
            }
            match (self.peek(), self.chars.get(self.at + 1)) {
                (Some('/'), Some('/')) => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                (Some('/'), Some('*')) => {
                    while self.at < self.chars.len() && !(self.peek() == Some('*') && self.chars.get(self.at + 1) == Some(&'/')) {
                        self.at += 1;
                    }
                    self.at = (self.at + 2).min(self.chars.len());
                }
                _ => return,
            }
        }
    }

    /// Nothing is left but what closes: a fence, a tag, a bracket too many.
    fn is_at_end(&mut self) -> bool {
        static CLOSERS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[\s}\];]|```|</[^<>]{0,60}>|<[|｜][^<>]{0,60}>)*$").expect("regex"));
        self.space();
        CLOSERS.is_match(&self.chars[self.at..].iter().collect::<String>())
    }

    /// `pair`: it belongs to a name in an object, and that object has names
    /// without quotes.
    fn value(&mut self, pair: Option<bool>) -> Option<Value> {
        self.space();
        match self.peek() {
            None => {
                self.cut = true;
                None
            }
            Some('{' | '[') if self.depth >= MAX_DEPTH => None,
            Some(open @ ('{' | '[')) => {
                self.depth += 1;
                let v = if open == '{' { self.object() } else { self.array() };
                self.depth -= 1;
                v
            }
            Some(q @ ('"' | '\'' | '“' | '”')) => self.string(q, pair).map(Value::String),
            Some(_) => self.word(),
        }
    }

    fn object(&mut self) -> Option<Value> {
        self.at += 1;
        let mut m = Map::new();
        let mut bare = false;
        loop {
            self.space();
            match self.peek() {
                None => {
                    self.cut = true;
                    return Some(Value::Object(m));
                }
                Some('}') => {
                    self.at += 1;
                    return Some(Value::Object(m));
                }
                Some(',') => {
                    self.at += 1;
                    continue;
                }
                _ => {}
            }
            let key = match self.peek() {
                Some(q @ ('"' | '\'' | '“' | '”')) => self.string(q, None)?,
                _ => {
                    bare = true;
                    let from = self.at;
                    while self.peek().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '$' | '.')) {
                        self.at += 1;
                    }
                    if self.at == from {
                        return None;
                    }
                    self.chars[from..self.at].iter().collect()
                }
            };
            if self.cut {
                return Some(Value::Object(m));
            }
            self.space();
            match self.peek() {
                Some(':' | '=') => self.at += 1,
                None => {
                    self.cut = true;
                    return Some(Value::Object(m));
                }
                _ => return None,
            }
            let v = self.value(Some(bare));
            if let Some(v) = v {
                m.insert(key, v);
            } else if !self.cut {
                return None;
            }
            if self.cut {
                return Some(Value::Object(m));
            }
            self.space();
            match self.peek() {
                Some(',' | '}') => {}
                None => {
                    self.cut = true;
                    return Some(Value::Object(m));
                }
                // A missing comma before the next key.
                Some('"' | '\'') => {}
                _ => return None,
            }
        }
    }

    fn array(&mut self) -> Option<Value> {
        self.at += 1;
        let mut a = Vec::new();
        loop {
            self.space();
            match self.peek() {
                None => {
                    self.cut = true;
                    return Some(Value::Array(a));
                }
                Some(']') => {
                    self.at += 1;
                    return Some(Value::Array(a));
                }
                Some(',') => {
                    self.at += 1;
                    continue;
                }
                _ => {}
            }
            match self.value(None) {
                Some(v) => a.push(v),
                None if self.cut => return Some(Value::Array(a)),
                None => return None,
            }
            if self.cut {
                return Some(Value::Array(a));
            }
        }
    }

    fn past_blanks(&self, mut at: usize) -> usize {
        while self.chars.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        at
    }

    /// What follows a quote that really ends a string.
    fn ends_here(&self, after: usize, quote: char, pair: Option<bool>) -> bool {
        let at = self.past_blanks(after);
        match self.chars.get(at) {
            None | Some('}' | ']' | ':') => true,
            Some(',') => pair.is_none_or(|bare| self.pair_follows(at + 1, quote, bare)),
            _ => false,
        }
    }

    /// Behind a comma: the next name of the object, written as its names are,
    /// and not a word of the text, as in `{ name: "shop", version: 1 }` or
    /// `print("hi", end="")`.
    fn pair_follows(&self, after: usize, quote: char, bare: bool) -> bool {
        let from = self.past_blanks(after);
        let word = self.chars[from..].iter().take_while(|c| c.is_alphanumeric() || matches!(**c, '_' | '-' | '$' | '.')).count();
        let sign = self.chars.get(self.past_blanks(from + word));
        word == 0 || bare && matches!(sign, Some(':' | '=')) || quote == '\'' && sign == Some(&':')
    }

    fn string(&mut self, quote: char, pair: Option<bool>) -> Option<String> {
        self.at += 1;
        let closes = |c: char| c == quote || (matches!(quote, '“' | '”') && matches!(c, '“' | '”' | '"'));
        let mut out = String::new();
        let mut kept = 0;
        while let Some(c) = self.peek() {
            self.at += 1;
            if closes(c) {
                // An unescaped quote inside the text is kept.
                if self.ends_here(self.at, quote, pair) {
                    self.odd |= kept % 2 == 1;
                    return Some(out);
                }
                // (The one in "it's" stands for itself.)
                let apostrophe = c == '\'' && out.ends_with(char::is_alphanumeric) && self.peek().is_some_and(char::is_alphanumeric);
                if matches!(quote, '"' | '\'') && !apostrophe {
                    kept += 1;
                    self.quotes = true;
                }
                out.push(c);
                continue;
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let Some(e) = self.peek() else { break };
            self.at += 1;
            match e {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                '"' | '\'' | '\\' | '/' => out.push(e),
                'u' => {
                    let hex: String = self.chars[self.at..(self.at + 4).min(self.chars.len())].iter().collect();
                    let unit = (hex.len() == 4).then(|| u32::from_str_radix(&hex, 16).ok()).flatten();
                    match unit {
                        Some(hi @ 0xD800..=0xDBFF) => {
                            self.at += 4;
                            let low: String = self.chars[self.at..(self.at + 6).min(self.chars.len())].iter().collect();
                            let lo = low.strip_prefix("\\u").and_then(|h| u32::from_str_radix(h, 16).ok()).filter(|l| (0xDC00..=0xDFFF).contains(l));
                            if let Some(lo) = lo {
                                self.at += 6;
                                out.extend(char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)));
                            } else {
                                out.push('\u{fffd}');
                            }
                        }
                        Some(u) => {
                            self.at += 4;
                            out.push(char::from_u32(u).unwrap_or('\u{fffd}'));
                        }
                        // "C:\users": not an escape.
                        None => out.push_str("\\u"),
                    }
                }
                // "C:\Program Files", "\d+": the backslash is meant.
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        }
        self.cut = true;
        Some(out)
    }

    fn word(&mut self) -> Option<Value> {
        let from = self.at;
        while self.peek().is_some_and(|c| !c.is_whitespace() && !matches!(c, ',' | '}' | ']' | ':')) {
            self.at += 1;
        }
        let w: String = self.chars[from..self.at].iter().collect();
        if self.at >= self.chars.len() {
            self.cut = true;
        }
        Some(match w.as_str() {
            "true" | "True" | "TRUE" => json!(true),
            "false" | "False" | "FALSE" => json!(false),
            "null" | "None" | "nil" | "undefined" => Value::Null,
            _ => match serde_json::from_str::<serde_json::Number>(&w) {
                Ok(n) => Value::Number(n),
                Err(_) if w.is_empty() => return None,
                Err(_) => Value::String(w),
            },
        })
    }
}

// ------------------------------------------------------------------- names

/// Names other CLIs (and the models trained on them) use for the same tool.
const TOOL_ALIASES: &[(&str, &[&str])] = &[
    ("read_file", &["read", "cat", "view", "view_file", "open_file", "open", "readfile", "file_read", "fs_read", "read_many_files", "get_file_contents"]),
    ("write_file", &["write", "create_file", "writefile", "file_write", "fs_write", "write_to_file", "create", "save_file"]),
    ("edit_file", &["edit", "multiedit", "multi_edit", "str_replace", "str_replace_editor", "str_replace_based_edit_tool", "replace", "replace_in_file", "file_edit", "search_replace", "strreplace", "edit_tool"]),
    ("apply_patch", &["patch", "applypatch", "apply_diff", "multi_tool_patch"]),
    ("exec", &["bash", "shell", "shell_command", "run_shell_command", "run_command", "run_terminal_cmd", "run_in_terminal", "execute_command", "execute_bash", "exec_command", "execute", "terminal", "powershell", "pwsh", "cmd", "local_shell", "container.exec", "command", "run", "sh"]),
    ("exec_session", &["bashoutput", "bash_output", "taskoutput", "task_output", "write_stdin", "killshell", "killbash", "kill_shell", "job_output", "job_kill", "process"]),
    ("find_files", &["glob", "globtool", "file_search", "find", "search_files", "find_file", "glob_file_search"]),
    ("grep", &["grep_search", "search_file_content", "ripgrep", "rg", "greptool", "search_text", "search_code", "search_in_files", "search"]),
    ("list_dir", &["ls", "list_directory", "list_files", "listdir", "dir", "list", "list_folder", "read_folder"]),
    ("web_fetch", &["webfetch", "fetch", "fetch_url", "read_url", "open_url", "http_get", "browse", "web_extract", "url_context"]),
    ("web_search", &["websearch", "google_web_search", "search_web", "google_search", "internet_search", "brave_search"]),
    ("todo_write", &["todowrite", "update_plan", "write_todos", "todo", "todolist", "set_todo_list", "manage_todo_list", "todos", "plan"]),
    ("spawn", &["task", "agent", "spawn_agent", "delegate_task", "delegate", "subagent", "launch_agent", "new_task"]),
    ("ask_user", &["askuserquestion", "ask_user_question", "request_user_input", "question", "ask", "clarify", "ask_followup_question"]),
    ("skill", &["load_skill", "activate_skill", "read_skill", "use_skill", "skill_view", "skills"]),
    ("memory", &["save_memory", "remember", "memory_write", "memory_read", "add_memory", "update_memory"]),
    ("code_search", &["codebase_search", "semantic_search", "codesearch"]),
    ("tool_search", &["toolsearch", "search_tools"]),
    ("git", &["git_status", "git_diff", "git_log", "git_show", "git_blame"]),
    // PUNI's own former tools.
    ("exec_session", &["list_exec_sessions"]),
    ("search_sessions", &["history_search"]),
];

fn tool_names(defs: &[Value]) -> Vec<&str> {
    defs.iter().filter_map(|d| d.pointer("/function/name").and_then(Value::as_str)).collect()
}

fn plain(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn bigrams(s: &str) -> Vec<(char, char)> {
    let c: Vec<char> = s.chars().collect();
    c.windows(2).map(|w| (w[0], w[1])).collect()
}

/// 0..1: how much two short names look alike.
pub fn likeness(a: &str, b: &str) -> f32 {
    let (ga, mut gb) = (bigrams(a), bigrams(b));
    let total = ga.len() + gb.len();
    if total == 0 {
        return 0.0;
    }
    let mut hits = 0;
    for g in ga {
        if let Some(i) = gb.iter().position(|x| *x == g) {
            gb.swap_remove(i);
            hits += 1;
        }
    }
    2.0 * hits as f32 / total as f32
}

/// The offered tool a name stands for.
pub fn resolve_name<'a>(defs: &'a [Value], name: &str) -> Option<&'a str> {
    let names = tool_names(defs);
    let mut bare = name.trim();
    for prefix in ["functions.", "functions/", "tools.", "tool.", "default_api.", "default_api:", "functions:", "repo_browser.", "$"] {
        bare = bare.strip_prefix(prefix).unwrap_or(bare);
    }
    // "exec:0", "exec_command<|channel|>json"
    let bare = bare.split("<|").next().unwrap_or(bare);
    let bare = bare.rsplit_once(':').filter(|(_, n)| n.bytes().all(|b| b.is_ascii_digit())).map(|(n, _)| n).unwrap_or(bare);
    if let Some(n) = names.iter().find(|n| **n == bare) {
        return Some(n);
    }
    let p = plain(bare);
    if p.is_empty() {
        return None;
    }
    if let Some(n) = names.iter().find(|n| plain(n) == p) {
        return Some(n);
    }
    let (target, _) = TOOL_ALIASES.iter().find(|(_, al)| al.iter().any(|a| plain(a) == p))?;
    names.into_iter().find(|n| n == target)
}

fn unknown_tool(defs: &[Value], name: &str) -> String {
    let names = tool_names(defs);
    let p = plain(name);
    let mut near: Vec<(f32, &str)> = names.iter().map(|n| (likeness(&plain(n), &p), *n)).filter(|(s, _)| *s >= 0.45).collect();
    near.sort_by(|a, b| b.0.total_cmp(&a.0));
    let hint = if near.is_empty() { String::new() } else { format!(" Did you mean {}?", near.iter().take(3).map(|(_, n)| format!("'{n}'")).collect::<Vec<_>>().join(" or ")) };
    let more = if names.contains(&"tool_search") { " More tools are found with tool_search and run with call_tool." } else { "" };
    format!("Error: there is no tool '{name}'.{hint} Available: {}.{more}", names.join(", "))
}

// --------------------------------------------------------------- arguments

const PATHS: &[&str] = &["file_path", "filepath", "filename", "file_name", "file", "absolute_path", "target_file", "abs_path", "relative_workspace_path"];
const DIRS: &[&str] = &["directory", "dir", "dir_path", "directory_path", "folder", "search_path", "root", "cwd", "search_directory", "path_to_search"];

/// (tool, real argument, other names for it)
const ARG_ALIASES: &[(&str, &str, &[&str])] = &[
    ("read_file", "path", PATHS),
    ("read_file", "offset", &["start_line", "line_start", "from_line", "start", "line_offset", "line"]),
    ("read_file", "limit", &["num_lines", "max_lines", "lines", "line_count", "n_lines", "count"]),
    ("write_file", "path", PATHS),
    ("write_file", "content", &["contents", "text", "file_text", "data", "body", "file_content", "new_text"]),
    ("edit_file", "path", PATHS),
    ("edit_file", "old_text", &["old_string", "old_str", "search", "old", "oldtext", "oldstring", "find", "search_string"]),
    ("edit_file", "new_text", &["new_string", "new_str", "replace", "replacement", "new", "newtext", "newstring", "replace_string", "content"]),
    ("edit_file", "replace_all", &["replaceall", "allow_multiple", "all"]),
    ("edit_file", "line_hint", &["line", "line_number", "start_line"]),
    ("apply_patch", "edits", &["changes"]),
    ("apply_patch", "patch", &["input", "diff", "patch_text"]),
    ("exec", "command", &["cmd", "script", "code", "commands", "bash", "input", "shell_command", "commandline"]),
    ("exec", "working_dir", &["workdir", "cwd", "directory", "dir", "dir_path", "working_directory", "workingdir", "path"]),
    ("exec_session", "session_id", &["id", "task_id", "shell_id", "bash_id", "job_id", "process_id", "sessionid"]),
    ("exec_session", "input", &["chars", "text", "stdin", "data"]),
    ("grep", "pattern", &["query", "regex", "search", "text", "search_term", "search_pattern", "q"]),
    ("grep", "path", DIRS),
    ("grep", "glob", &["include", "include_pattern", "file_pattern", "includes", "file_glob", "globs"]),
    ("grep", "case_insensitive", &["-i", "ignore_case", "i", "caseinsensitive"]),
    ("grep", "context_before", &["-b", "before", "before_context"]),
    ("grep", "context_after", &["-a", "after", "after_context"]),
    ("grep", "head_limit", &["max_results", "limit", "max_count", "max_matches"]),
    ("find_files", "glob", &["pattern", "glob_pattern", "file_pattern", "include"]),
    ("find_files", "query", &["name", "filename", "search", "q", "file_name"]),
    ("find_files", "path", DIRS),
    ("find_files", "head_limit", &["limit", "max_results"]),
    ("list_dir", "path", DIRS),
    ("list_dir", "max_entries", &["limit"]),
    ("web_fetch", "url", &["uri", "link", "href", "address", "urls"]),
    ("web_search", "query", &["q", "search_query", "search_term", "queries", "text", "keywords"]),
    ("web_search", "count", &["num_results", "max_results", "limit", "n", "numresults"]),
    ("spawn", "task", &["prompt", "instructions", "instruction", "message", "goal", "objective", "description"]),
    ("spawn", "label", &["name", "title", "description"]),
    ("spawn", "agent", &["subagent_type", "agent_type", "type", "role", "agent_name"]),
    ("skill", "name", &["skill", "skill_name", "id"]),
    ("todo_write", "todos", &["plan", "items", "tasks", "list", "todo_list", "steps"]),
    ("code_search", "query", &["q", "search", "pattern", "text"]),
    ("code_search", "path", DIRS),
    ("memory", "content", &["text", "fact", "memory", "note", "value"]),
    ("message", "content", &["text", "message", "body", "msg", "caption"]),
    ("message", "media", &["files", "attachments", "file", "attachment", "media_paths", "file_paths", "file_path", "paths", "path", "images", "image"]),
    ("git", "action", &["command", "subcommand", "op"]),
    ("git", "path", PATHS),
    ("message", "content", &["text", "message", "body"]),
    ("call_tool", "name", &["tool", "tool_name"]),
    ("call_tool", "arguments", &["args", "parameters", "params", "input"]),
];

/// Arguments that hold a path: "C:\temp\new" sent without doubled backslashes
/// arrives with a tab and a line break in it.
const PATH_ARGS: &[&str] = &["path", "working_dir", "new_path", "file_path"];

fn mend_path(s: &str) -> Option<String> {
    if !s.contains(['\t', '\n', '\r', '\u{8}', '\u{c}']) {
        return None;
    }
    let drive = s.as_bytes().get(1) == Some(&b':') || s.starts_with(['\\', '.']);
    if !drive && !s.contains('\\') {
        return Some(s.trim().to_string()).filter(|t| t != s);
    }
    Some(s.trim_end_matches(['\n', '\r']).replace('\t', "\\t").replace('\n', "\\n").replace('\r', "\\r").replace('\u{8}', "\\b").replace('\u{c}', "\\f"))
}

fn types_of(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() || n.as_f64().is_some_and(|f| f.fract() == 0.0) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `v` as the type the schema asks for; `None` when it already is, or cannot be.
fn coerce(v: &Value, schema: &Value) -> Option<Value> {
    let want = types_of(schema);
    let have = kind_of(v);
    if want.is_empty() || want.contains(&have) || (have == "integer" && want.contains(&"number")) {
        return None;
    }
    for t in &want {
        let out = match (*t, v) {
            ("integer" | "number", Value::String(s)) => {
                let s = s.trim();
                s.parse::<i64>().ok().map(|n| json!(n)).or_else(|| s.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| if *t == "integer" { json!(f.round() as i64) } else { json!(f) }))
            }
            ("integer", Value::Number(n)) => n.as_f64().map(|f| json!(f.round() as i64)),
            ("boolean", Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" | "on" => Some(json!(true)),
                "false" | "no" | "0" | "off" | "" => Some(json!(false)),
                _ => None,
            },
            ("boolean", Value::Number(n)) => Some(json!(n.as_f64() != Some(0.0))),
            ("array", Value::String(s)) => match parse_args(s) {
                Parsed::Good(a @ Value::Array(_)) | Parsed::Mended(a @ Value::Array(_)) if s.trim_start().starts_with('[') => Some(a),
                _ if schema.pointer("/items/type").and_then(Value::as_str) == Some("string") => Some(json!([s])),
                _ => None,
            },
            ("array", Value::Object(_)) => Some(json!([v])),
            ("object", Value::String(s)) => match parse_args(s) {
                Parsed::Good(o @ Value::Object(_)) | Parsed::Mended(o @ Value::Object(_)) => Some(o),
                _ => None,
            },
            ("string", Value::Number(_) | Value::Bool(_)) => Some(json!(v.to_string())),
            // ["-c", "ls"] for a command, lines for a text.
            ("string", Value::Array(a)) if a.iter().all(Value::is_string) => Some(json!(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(if a.len() == 1 { "" } else { "\n" }))),
            _ => None,
        };
        if out.is_some() {
            return out;
        }
    }
    None
}

fn definition<'a>(defs: &'a [Value], name: &str) -> Option<&'a Value> {
    defs.iter().find(|d| d.pointer("/function/name").and_then(Value::as_str) == Some(name)).and_then(|d| d.pointer("/function/parameters"))
}

/// A command given as a list of words: as text, each word one word of it, and
/// the shell that has to read it. `bash`: this PC has Git Bash.
fn as_command(words: &[String], bash: bool) -> (String, Option<&'static str>) {
    fn joined(words: &[String], quoted: impl Fn(&str) -> String) -> String {
        // What stands alone like this is meant for the shell.
        let operator = |w: &str| matches!(w, "&&" | "||" | "|" | ";" | ">" | ">>" | "<" | "2>&1" | "2>/dev/null");
        words.iter().map(|w| if operator(w) { w.clone() } else { quoted(w) }).collect::<Vec<_>>().join(" ")
    }
    let harmless = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || "_-+=:,./@%".contains(c));
    let for_bash = |w: &str| if harmless(w) { w.to_string() } else { format!("'{}'", w.replace('\'', r"'\''")) };
    let for_power = |w: &str| if harmless(w) && !w.contains(',') && !w.starts_with('@') { w.to_string() } else { format!("'{}'", w.replace('\'', "''")) };
    let for_cmd = |w: &str| if w.is_empty() || w.contains(|c: char| c.is_whitespace() || "&|<>()^\"".contains(c)) { format!("\"{}\"", w.replace('"', "\\\"")) } else { w.to_string() };
    let power = |words: &[String]| (format!("{}{}", if harmless(&words[0]) { "" } else { "& " }, joined(words, for_power)), Some("powershell"));
    let first = words[0].as_str();
    let name = first.rsplit(['/', '\\']).next().unwrap_or(first).to_lowercase();
    let name = name.trim_end_matches(".exe");
    // The words behind an option of a shell.
    let behind = |is: &dyn Fn(&str) -> bool| words.iter().skip(1).position(|w| is(&w.to_lowercase())).map(|i| &words[i + 2..]).filter(|w| !w.is_empty());
    match name {
        _ if plain(first) == "applypatch" => (words.join(" "), None),
        "bash" | "sh" | "zsh" => match behind(&|w| w.starts_with('-') && !w.starts_with("--") && w.ends_with('c')) {
            Some([script]) => (script.clone(), Some("bash")),
            _ => (joined(words, for_bash), Some("bash")),
        },
        "cmd" => match behind(&|w| matches!(w, "/c" | "/k")) {
            Some([script]) => (script.clone(), Some("cmd")),
            Some(rest) => (joined(rest, for_cmd), Some("cmd")),
            None => (joined(words, for_cmd), Some("cmd")),
        },
        "powershell" | "pwsh" => {
            let valued = |w: &str| ["-executionpolicy", "-ep", "-ex", "-inputformat", "-outputformat", "-windowstyle", "-version"].contains(&w);
            // `powershell Get-Date`: without an option it is a command, too.
            let bare = (1..words.len()).find(|i| !words[*i].starts_with('-') && !valued(&words[*i - 1].to_lowercase()));
            let bare = bare.filter(|i| name == "powershell" && words[1..*i].iter().all(|w| !w.to_lowercase().starts_with("-f") && !w.to_lowercase().starts_with("-e") || valued(&w.to_lowercase())));
            match behind(&|w| w.len() > 1 && "-command".starts_with(w)).or_else(|| bare.map(|i| &words[i..])) {
                Some(script) => (script.join(" "), Some("powershell")),
                None if bash => (joined(words, for_bash), Some("bash")),
                None => power(words),
            }
        }
        // Not words, but commands one after the other.
        _ if first.contains(char::is_whitespace) && !first.contains(['/', '\\']) => (words.join("\n"), None),
        _ => {
            // `Get-ChildItem`, `dir /b`: written for another shell than Bash.
            let kind = super::shell_pick::pick(&joined(words, for_bash), None).map(|p| p.dialect());
            match kind {
                Ok(Dialect::Cmd) => (joined(words, for_cmd), Some("cmd")),
                Ok(Dialect::PowerShell) => power(words),
                _ if bash => (joined(words, for_bash), None),
                _ => power(words),
            }
        }
    }
}

/// Whether a value holds no text at all: `""`, `[]`, `{}`, `null`.
fn is_nothing(v: &Value) -> bool {
    match v {
        Value::Null | Value::Object(_) => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.iter().all(is_nothing),
        _ => false,
    }
}

/// Other CLIs' conventions that are more than a name.
fn special_cases(name: &str, args: &mut Map<String, Value>) {
    let num = |v: Option<&Value>| v.and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())));
    match name {
        "read_file" => {
            // start_line/end_line → offset/limit
            if let (Some(end), None) = (num(args.get("end_line").or_else(|| args.get("line_end"))), args.get("limit")) {
                let start = num(args.get("offset")).unwrap_or(1.0);
                if end >= start {
                    args.insert("limit".into(), json!((end - start) as u64 + 1));
                }
            }
            // An offset of 0 means the beginning.
            if num(args.get("offset")) == Some(0.0) {
                args.remove("offset");
            }
            // `src/a.rs:10-20`, as code_search names a place; `a.rs#L10-L20`.
            if let Some((path, from, to)) = args.get("path").and_then(Value::as_str).and_then(place_in_file) {
                args.insert("path".into(), json!(path));
                if !args.contains_key("offset") {
                    args.insert("offset".into(), json!(from));
                    if let Some(to) = to.filter(|_| !args.contains_key("limit")) {
                        args.insert("limit".into(), json!(to - from + 1));
                    }
                }
            }
            // A list of files: the first one (the model sees that and asks for the rest).
            if let Some(first) = args.get("path").and_then(Value::as_array).and_then(|a| a.first()).cloned() {
                args.insert("path".into(), first);
            }
        }
        "exec" => {
            // A `command` without a text beside a `cmd` would leave the shell
            // running `cmd` while every check read the empty one: one name only.
            for (alias, real) in [("cmd", "command"), ("workdir", "working_dir")] {
                let twice = args.contains_key(alias);
                if args.get(real).is_some_and(|v| (twice || v.is_string()) && is_nothing(v)) {
                    args.remove(real);
                }
            }
            for (alias, real) in [("cmd", "command"), ("workdir", "working_dir"), ("max_output_tokens", "max_output_chars")] {
                if !args.contains_key(real) {
                    if let Some(v) = args.remove(alias) {
                        args.insert(real.into(), v);
                    }
                }
            }
            // ["bash", "-lc", "ls"] or ["ls", "-la"], also written as text
            let words: Vec<String> = match args.get("command") {
                Some(Value::Array(a)) => a.iter().filter_map(|w| w.as_str().map(str::to_string).or_else(|| (w.is_number() || w.is_boolean()).then(|| w.to_string()))).collect(),
                Some(Value::String(s)) if s.trim_start().starts_with("[\"") => serde_json::from_str(s.trim()).unwrap_or_default(),
                _ => Vec::new(),
            };
            if !words.is_empty() {
                let (text, shell) = as_command(&words, super::shell_env::shells().bash.is_some());
                args.insert("command".into(), json!(text));
                if let Some(shell) = shell.filter(|_| args.get("shell").is_none_or(Value::is_null)) {
                    args.insert("shell".into(), json!(shell));
                }
            }
            if let Some(t) = num(args.get("max_runtime")).filter(|t| *t >= 100_000.0) {
                args.insert("max_runtime".into(), json!((t / 1000.0).ceil() as u64));
            }
            let background = ["run_in_background", "background", "is_background", "detach"].iter().any(|k| args.get(*k).is_some_and(|v| v == &json!(true) || v == &json!("true")));
            if background {
                args.insert("background".into(), json!(true));
            }
            if args.get("yield_time_ms").is_some_and(Value::is_null) {
                args.remove("yield_time_ms");
            }
            // How long other CLIs wait for a command, in milliseconds or seconds.
            // Here it goes on after that: a build is not killed for it.
            for (k, unit) in [("timeout", 0.0), ("timeout_ms", 1.0), ("timeoutMs", 1.0), ("timeout_seconds", 1000.0), ("timeout_sec", 1000.0), ("timeout_s", 1000.0)] {
                let Some(t) = args.remove(k).and_then(|v| num(Some(&v))).filter(|t| *t > 0.0 && !background) else { continue };
                let unit = if unit > 0.0 { unit } else if t < 1_000.0 { 1000.0 } else { 1.0 };
                args.entry("yield_time_ms").or_insert(json!((t * unit).min(crate::exec_sessions::MAX_YIELD_MS as f64) as u64));
            }
        }
        "write_file" => {
            // The answer to a question of the tool; the schema does not list it.
            if args.get("confirm").and_then(Value::as_str).is_some_and(|c| c.eq_ignore_ascii_case("true")) {
                args.insert("confirm".into(), json!(true));
            }
        }
        "grep" => {
            // Not in the schema, but models know it from ripgrep.
            if ["-U", "dotall", "multi_line"].iter().any(|k| args.get(*k).is_some_and(|v| v == &json!(true) || v == &json!("true"))) {
                args.insert("multiline".into(), json!(true));
            }
            if let Some(c) = num(args.get("context").or_else(|| args.get("-C")).or_else(|| args.get("context_lines"))) {
                for k in ["context_before", "context_after"] {
                    args.entry(k).or_insert(json!(c.max(0.0) as u64));
                }
            }
        }
        "web_fetch" => {
            if let Some(first) = args.get("url").and_then(Value::as_array).and_then(|a| a.first()).cloned() {
                args.insert("url".into(), first);
            }
        }
        "web_search" => {
            if let Some(a) = args.get("query").and_then(Value::as_array).cloned() {
                args.insert("query".into(), json!(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")));
            }
        }
        "todo_write" => {
            // Codex' update_plan: {plan: [{step, status}]}
            for item in args.get_mut("todos").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(o) = item.as_object_mut().filter(|o| !o.contains_key("content")) {
                    for k in ["step", "description", "text", "title", "task", "name"] {
                        if let Some(v) = o.get(k).cloned() {
                            o.insert("content".into(), v);
                            break;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// "src/a.rs:10-20" → the file, 10 and 20.
fn place_in_file(path: &str) -> Option<(String, u64, Option<u64>)> {
    static PLACE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(.*?[^:/\\\s])(?::(\d+)(?:-(\d+)|:\d+)?|#L(\d+)(?:-L?(\d+))?)$").expect("regex"));
    let c = PLACE.captures(path.trim())?;
    let n = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<u64>().ok());
    let from = n(2).or_else(|| n(4)).filter(|n| *n > 0)?;
    Some((c[1].to_string(), from, n(3).or_else(|| n(5)).filter(|to| *to >= from)))
}

/// The edits of a patch, each with its own path, action and the names the
/// schema has: what looks at a call (questions, rules, summaries) reads those.
fn mend_edits(args: &mut Map<String, Value>) {
    fn rename(from: &mut Map<String, Value>) {
        for (tool, real, others) in ARG_ALIASES {
            if *tool != "edit_file" || from.contains_key(*real) {
                continue;
            }
            let hit = others.iter().find_map(|o| from.keys().find(|k| k.eq_ignore_ascii_case(o)).cloned());
            if let Some(v) = hit.and_then(|k| from.remove(&k)) {
                from.insert((*real).to_string(), v);
            }
        }
    }
    if let Some(dry) = args.get("dry_run").and_then(|v| coerce(v, &json!({ "type": "boolean" }))) {
        args.insert("dry_run".into(), dry);
    }
    if args.contains_key("patch") && !args.contains_key("edits") {
        return;
    }
    if !args.contains_key("edits") {
        // One edit without the list around it.
        rename(args);
        if !args.contains_key("path") {
            return;
        }
        let of_the_call: Vec<(String, Value)> = ["working_dir", "dry_run"].iter().filter_map(|k| args.remove_entry(*k)).collect();
        let one = Value::Object(std::mem::take(args));
        args.insert("edits".into(), json!([one]));
        args.extend(of_the_call);
    }
    let outer = ["path", "file_path"].iter().find_map(|k| args.get(*k)).cloned();
    for e in args.get_mut("edits").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
        rename(e);
        if let Some(p) = outer.as_ref().filter(|_| !e.contains_key("path")) {
            e.insert("path".into(), p.clone());
        }
        for k in ["path", "new_path"] {
            if let Some(fixed) = e.get(k).and_then(Value::as_str).and_then(mend_path) {
                e.insert(k.into(), json!(fixed));
            }
        }
        if let Some(all) = e.get("replace_all").and_then(|v| coerce(v, &json!({ "type": "boolean" }))) {
            e.insert("replace_all".into(), all);
        }
        let filled = |k: &str| e.get(k).and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty());
        if !filled("action") && !e.contains_key("edits") {
            let action = if filled("new_path") { "move" } else if e.get("old_text").and_then(Value::as_str).is_some_and(|t| !t.is_empty()) { "replace" } else { "create" };
            e.insert("action".into(), json!(action));
        }
    }
}

/// Argument names and types as the tool's schema has them.
pub fn mend_args(defs: &[Value], name: &str, args: &mut Value) {
    let Some(map) = args.as_object_mut() else { return };
    let schema = definition(defs, name);
    let known = |k: &str| schema.and_then(|s| s.pointer("/properties")).is_some_and(|p| p.get(k).is_some());
    // Names written with other capitals, or with dashes.
    if let Some(props) = schema.and_then(|s| s.get("properties")).and_then(Value::as_object) {
        let odd: Vec<String> = map.keys().filter(|k| !props.contains_key(*k)).cloned().collect();
        for k in odd {
            if let Some(real) = props.keys().find(|p| plain(p) == plain(&k) && !map.contains_key(*p)) {
                if let Some(v) = map.remove(&k) {
                    map.insert(real.clone(), v);
                }
            }
        }
    }
    for (tool, real, others) in ARG_ALIASES {
        if *tool != name || map.contains_key(*real) {
            continue;
        }
        let hit = others.iter().find_map(|o| map.keys().find(|k| k.eq_ignore_ascii_case(o) && !known(k)).cloned());
        if let Some(k) = hit {
            if let Some(v) = map.remove(&k) {
                map.insert((*real).to_string(), v);
            }
        }
    }
    special_cases(name, map);
    if let Some(props) = schema.and_then(|s| s.get("properties")).and_then(Value::as_object) {
        for (k, sch) in props {
            if let Some(v) = map.get(k).and_then(|v| coerce(v, sch)) {
                map.insert(k.clone(), v);
            }
        }
    }
    if name == "apply_patch" {
        mend_edits(map);
    }
    for k in PATH_ARGS {
        if let Some(fixed) = map.get(*k).and_then(Value::as_str).and_then(mend_path) {
            map.insert((*k).to_string(), json!(fixed));
        }
    }
}

/// Names what is missing, with the tool's own description of it.
fn missing(defs: &[Value], name: &str, args: &Value) -> Option<String> {
    let schema = definition(defs, name)?;
    let required = schema.get("required").and_then(Value::as_array)?;
    let gone: Vec<String> = required
        .iter()
        .filter_map(Value::as_str)
        .filter(|k| args.get(*k).is_none_or(Value::is_null))
        // To go ahead with a text that is kept, only its file is named.
        .filter(|k| !(name == "write_file" && *k == "content" && args.get("confirm") == Some(&json!(true))))
        .map(|k| {
            let p = schema.pointer(&format!("/properties/{k}"));
            let d = p.and_then(|p| p.get("description")).and_then(Value::as_str).unwrap_or("");
            let t = p.map(types_of).unwrap_or_default().join(" or ");
            if d.is_empty() { format!("'{k}' ({t})") } else { format!("'{k}' ({t}: {d})") }
        })
        .collect();
    if gone.is_empty() {
        return None;
    }
    let sent: Vec<&str> = args.as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default();
    Some(format!("Error: {name} was called without {}. Arguments sent: {}.", gone.join(" and "), if sent.is_empty() { "none".into() } else { sent.join(", ") }))
}

/// A patch sent through the shell becomes the call it stands for: what watches
/// over file changes (questions, checkpoints, the look at the result) has to
/// see one.
fn from_shell(defs: &[Value], p: super::patch::InCommand, args: Value) -> Prepared {
    let error = if definition(defs, "apply_patch").is_none() {
        "Error: nothing was run: patches are applied by the tool apply_patch, which is not available here."
    } else if !p.rest.is_empty() {
        "Error: nothing was run: this command holds a patch and something else. Call the tool apply_patch with the patch (argument 'patch'), then exec with the rest."
    } else {
        let mut call = json!({ "patch": p.patch });
        let dir = args.get("working_dir").and_then(Value::as_str).filter(|d| !d.trim().is_empty());
        if let Some(d) = match (dir, p.dir) {
            (Some(a), Some(b)) => Some(std::path::Path::new(a).join(crate::workspaces::native_path(&b)).to_string_lossy().into_owned()),
            (a, b) => b.or(a.map(str::to_string)),
        } {
            call["working_dir"] = json!(d);
        }
        return Prepared { name: "apply_patch".into(), args: call, error: None };
    };
    Prepared { name: "exec".into(), args, error: Some(error.into()) }
}

/// `str_replace_editor` and its relatives: one tool whose `command` says which
/// of ours is meant.
fn from_editor(name: &str, raw_args: &str) -> Option<(&'static str, Value)> {
    if !matches!(plain(name).as_str(), "strreplaceeditor" | "strreplacebasededittool") {
        return None;
    }
    let (Parsed::Good(Value::Object(mut args)) | Parsed::Mended(Value::Object(mut args))) = parse_args(raw_args) else { return None };
    let command = args.remove("command")?;
    let tool = match command.as_str()? {
        "view" => {
            let range: Vec<i64> = args.remove("view_range").and_then(|r| r.as_array().map(|r| r.iter().filter_map(Value::as_i64).collect())).unwrap_or_default();
            if let [from, to, ..] = range[..] {
                args.insert("offset".into(), json!(from.max(1)));
                // -1: to the end.
                if to >= from {
                    args.insert("limit".into(), json!(to - from + 1));
                }
            }
            "read_file"
        }
        "create" => "write_file",
        "str_replace" => {
            // Left out, it means that old_str goes.
            if !["new_str", "new_string", "new_text"].iter().any(|k| args.contains_key(*k)) {
                args.insert("new_text".into(), json!(""));
            }
            "edit_file"
        }
        "insert" => {
            let path = args.get("path").and_then(Value::as_str)?;
            let line = args.get("insert_line").and_then(Value::as_u64)?;
            let text = ["new_str", "insert_text", "text"].iter().find_map(|k| args.get(*k)).and_then(Value::as_str)?;
            let added: String = text.lines().map(|l| format!("+{l}\n")).collect();
            return Some(("apply_patch", json!({ "patch": format!("*** Begin Patch\n*** Update File: {path}\n@@ -{line},0 +{line},1 @@\n{added}*** End Patch") })));
        }
        _ => return None,
    };
    Some((tool, Value::Object(args)))
}

/// ripgrep's own arguments as a call of `grep` or `find_files`; `None` when
/// they ask for something those do not do.
fn from_rg(words: &[String]) -> Option<(&'static str, Value)> {
    let mut args = Map::new();
    let (mut globs, mut types, mut patterns, mut plain) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut names_only, mut flags_end) = (false, false);
    let mut it = words.iter();
    while let Some(w) = it.next() {
        if flags_end || !w.starts_with('-') || w == "-" {
            plain.push(w.clone());
            continue;
        }
        if w == "--" {
            flags_end = true;
            continue;
        }
        let (flag, mut value) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f.to_string(), Some(v.to_string())),
            // "-C3", "-g*.rs"
            _ if !w.starts_with("--") && w.len() > 2 && matches!(w.as_bytes()[1], b'A' | b'B' | b'C' | b'g' | b't' | b'e') => (w.get(..2)?.to_string(), Some(w.get(2..)?.to_string())),
            _ => (w.clone(), None),
        };
        // "-ni"
        let short: Vec<String> = if flag.starts_with("--") || flag.len() == 2 { vec![flag] } else { flag[1..].chars().map(|c| format!("-{c}")).collect() };
        for f in &short {
            let mut next = || value.take().or_else(|| it.next().cloned());
            match f.as_str() {
                "-n" | "--line-number" | "-H" | "--with-filename" | "--no-heading" | "--heading" | "--hidden" | "-." | "-s" | "--no-messages" => {}
                "--color" | "--colour" | "--sort" => drop(next()?),
                "-i" | "--ignore-case" => drop(args.insert("case_insensitive".into(), json!(true))),
                "-F" | "--fixed-strings" => drop(args.insert("fixed_strings".into(), json!(true))),
                "-l" | "--files-with-matches" => drop(args.insert("output_mode".into(), json!("files_with_matches"))),
                "-c" | "--count" => drop(args.insert("output_mode".into(), json!("count"))),
                "-U" | "--multiline" | "--multiline-dotall" => drop(args.insert("multiline".into(), json!(true))),
                "-u" | "--no-ignore" => drop(args.insert("include_ignored".into(), json!(true))),
                "-g" | "--glob" | "--iglob" => globs.push(next()?),
                "-t" | "--type" => types.push(next()?),
                "-e" | "--regexp" => patterns.push(next()?),
                "-A" | "--after-context" => drop(args.insert("context_after".into(), json!(next()?.parse::<u64>().ok()?))),
                "-B" | "--before-context" => drop(args.insert("context_before".into(), json!(next()?.parse::<u64>().ok()?))),
                "-C" | "--context" => {
                    let n = next()?.parse::<u64>().ok()?;
                    args.insert("context_before".into(), json!(n));
                    args.insert("context_after".into(), json!(n));
                }
                "--files" => names_only = true,
                _ => return None,
            }
        }
    }
    // Any of several patterns counts: one after the other as ripgrep itself puts
    // them together. (A bar as `[|]`: `grep` tries `\|` as "or", too.)
    if patterns.len() > 1 {
        let literal = args.remove("fixed_strings").is_some();
        let each: Vec<String> = patterns.iter().map(|p| if literal { regex::escape(p).replace(r"\|", "[|]") } else { p.clone() }).collect();
        let any = format!("(?:{})", each.join(")|(?:"));
        // What is wrong with one of them ripgrep says best.
        if names_only || each.iter().chain([&any]).any(|p| regex::Regex::new(p).is_err()) {
            return None;
        }
        patterns = vec![any];
    }
    let mut plain = plain.into_iter();
    if let Some(p) = patterns.pop() {
        args.insert("pattern".into(), json!(p));
    } else if !names_only {
        args.insert("pattern".into(), json!(plain.next()?));
    }
    if let Some(p) = plain.next() {
        args.insert("path".into(), json!(p));
    }
    // Several folders are one search each.
    if plain.next().is_some() {
        return None;
    }
    for (k, list) in [("glob", globs), ("type", types)] {
        if !list.is_empty() {
            args.insert(k.into(), json!(list.join(",")));
        }
    }
    Some((if names_only { "find_files" } else { "grep" }, Value::Object(args)))
}

/// Makes a call ready to run. `cut_by_limit`: the reply ended at the output limit.
pub fn prepare(defs: &[Value], name: &str, raw_args: &str, cut_by_limit: bool) -> Prepared {
    if let Some((tool, args)) = from_editor(name, raw_args) {
        return prepare(defs, tool, &args.to_string(), cut_by_limit);
    }
    let real = resolve_name(defs, name).map(str::to_string);
    let shown = real.clone().unwrap_or_else(|| name.to_string());
    let parsed = parse_args(raw_args);
    let (mut args, error) = match parsed {
        Parsed::Good(v) | Parsed::Mended(v) => match v {
            Value::Object(_) => (v, None),
            // A bare list for a tool with one list argument ([{…}] for todo_write).
            Value::Array(_) => {
                let one = definition(defs, &shown).and_then(|s| s.get("required")).and_then(Value::as_array).filter(|r| r.len() == 1).and_then(|r| r[0].as_str()).map(str::to_string);
                match one {
                    Some(k) => (json!({ k: v }), None),
                    None if shown == "apply_patch" => (json!({ "edits": v }), None),
                    None => (json!({}), Some(format!("Error: the arguments of {shown} must be a JSON object, not a list."))),
                }
            }
            _ => (json!({}), Some(format!("Error: the arguments of {shown} must be a JSON object."))),
        },
        Parsed::CutOff => {
            let why = if cut_by_limit { "because the reply reached the output limit" } else { "(incomplete JSON)" };
            let how = match shown.as_str() {
                "write_file" | "apply_patch" | "edit_file" if definition(defs, "apply_patch").is_some() => " Write long content in parts: first a file with the beginning, then apply_patch with action \"append\" for each further part; keep every call under about 150 lines.",
                _ => " Send it again, shorter.",
            };
            (json!({}), Some(format!("Error: the call to {shown} was cut off {why}, so nothing was run.{how}")))
        }
        Parsed::Broken(e) => (json!({}), Some(format!("Error: the arguments of {shown} are not valid JSON ({e}). Nothing was run. Send the call again with one JSON object; escape quotes, backslashes and line breaks inside strings."))),
    };
    let Some(mut real) = real else {
        return Prepared { name: name.to_string(), args, error: Some(unknown_tool(defs, name)) };
    };
    if error.is_some() {
        return Prepared { name: real, args, error };
    }
    if plain(name) == "rg" && args.get("args").is_some() {
        let words: Vec<String> = match coerce(&args["args"], &json!({ "type": "array", "items": { "type": "string" } })).as_ref().unwrap_or(&args["args"]) {
            Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => Vec::new(),
        };
        return match from_rg(&words).filter(|(tool, _)| definition(defs, tool).is_some()) {
            Some((tool, args)) => prepare(defs, tool, &args.to_string(), cut_by_limit),
            None => Prepared { name: "rg".into(), args: json!({ "args": words }), error: None },
        };
    }
    // Cline's search_files looks for a text, that of others for names.
    if real == "find_files" && args.get("regex").and_then(Value::as_str).is_some_and(|r| !r.trim().is_empty()) && definition(defs, "grep").is_some() {
        real = "grep".into();
    }
    mend_args(defs, &real, &mut args);
    // Several edits of one file (MultiEdit, pi's edit).
    if real == "edit_file" && args.get("old_text").is_none() && args.get("edits").is_some_and(|e| !e.is_null()) {
        if definition(defs, "apply_patch").is_none() {
            return Prepared { name: real, args, error: Some("Error: nothing was changed: edit_file takes one change per call (path, old_text, new_text). Send one call for each.".into()) };
        }
        real = "apply_patch".into();
        mend_args(defs, &real, &mut args);
    }
    if let Some(patch) = args.get("command").and_then(Value::as_str).filter(|_| real == "exec").and_then(super::patch::in_command) {
        return from_shell(defs, patch, args);
    }
    // KillShell and friends end a session.
    if real == "exec_session" && plain(name).contains("kill") {
        args["terminate"] = json!(true);
    }
    if real == "exec_session" && plain(name).contains("list") {
        return Prepared { name: real, args: json!({ "action": "list" }), error: None };
    }
    // Ctrl+C typed into a program: it reads from a pipe, where that is a letter.
    if real == "exec_session" && args.get("input").and_then(Value::as_str).is_some_and(|t| matches!(t.trim_matches(['\n', '\r', ' ']).to_ascii_lowercase().as_str(), "\u{3}" | "^c" | "<ctrl-c>" | "<c-c>" | "ctrl+c" | "ctrl-c")) {
        args = json!({ "session_id": args.get("session_id"), "terminate": true });
    }
    // git_diff says itself what it is to do.
    if real == "git" && args.get("action").and_then(Value::as_str).is_none_or(|a| a.trim().is_empty()) {
        if let Some(action) = plain(name).strip_prefix("git").filter(|a| !a.is_empty()) {
            args["action"] = json!(action);
        }
    }
    let error = missing(defs, &real, &args);
    Prepared { name: real, args, error }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs() -> Vec<Value> {
        let d = |name: &str, props: Value, req: Value| json!({ "type": "function", "function": { "name": name, "parameters": { "type": "object", "properties": props, "required": req } } });
        vec![
            d("read_file", json!({ "path": { "type": "string", "description": "The file path to read" }, "offset": { "type": "integer" }, "limit": { "type": "integer" }, "force": { "type": "boolean" } }), json!(["path"])),
            d("write_file", json!({ "path": { "type": "string" }, "content": { "type": "string", "description": "The content" } }), json!(["path", "content"])),
            d("edit_file", json!({ "path": { "type": "string" }, "old_text": { "type": "string" }, "new_text": { "type": "string" }, "replace_all": { "type": "boolean" } }), json!(["path", "old_text", "new_text"])),
            d("exec", json!({ "command": { "type": "string" }, "cmd": { "type": "string" }, "working_dir": { "type": "string" }, "max_runtime": { "type": "integer" }, "shell": { "type": ["string", "null"] }, "yield_time_ms": { "type": ["integer", "null"] } }), json!([])),
            d("todo_write", json!({ "todos": { "type": "array", "items": { "type": "object" } } }), json!(["todos"])),
            d("grep", json!({ "pattern": { "type": "string" }, "path": { "type": "string" }, "glob": { "type": "string" }, "case_insensitive": { "type": "boolean" }, "context_before": { "type": "integer" }, "context_after": { "type": "integer" } }), json!(["pattern"])),
            d("find_files", json!({ "path": { "type": "string" }, "glob": { "type": "string" } }), json!([])),
            d("search_sessions", json!({ "query": { "type": "string" }, "limit": { "type": "integer" } }), json!([])),
            d("exec_session", json!({ "session_id": { "type": "string" }, "terminate": { "type": "boolean" } }), json!(["session_id"])),
            d("apply_patch", json!({ "edits": { "type": "array" }, "patch": { "type": "string" } }), json!([])),
        ]
    }

    fn ready(name: &str, args: &str) -> Prepared {
        let p = prepare(&defs(), name, args, false);
        assert_eq!(p.error, None, "{name} {args}");
        p
    }

    #[test]
    fn places_and_keys_are_understood() {
        for (path, want) in [
            ("src/words.rs:10-20", json!({ "path": "src/words.rs", "offset": 10, "limit": 11 })),
            ("src/words.rs:10", json!({ "path": "src/words.rs", "offset": 10 })),
            ("words.rs:10:5", json!({ "path": "words.rs", "offset": 10 })),
            ("a.md#L3-L9", json!({ "path": "a.md", "offset": 3, "limit": 7 })),
            ("C:/x/a.rs:7", json!({ "path": "C:/x/a.rs", "offset": 7 })),
            ("C:/x/a.rs", json!({ "path": "C:/x/a.rs" })),
            ("a.rs:20-10", json!({ "path": "a.rs", "offset": 20 })),
            ("a#L", json!({ "path": "a#L" })),
        ] {
            assert_eq!(ready("read_file", &json!({ "path": path }).to_string()).args, want, "{path}");
        }
        // What was given counts.
        assert_eq!(ready("read_file", r#"{"path":"a.rs:10-20","offset":1,"limit":5}"#).args, json!({ "path": "a.rs", "offset": 1, "limit": 5 }));
        for key in ["\u{3}", "\u{3}\n", "^C", "Ctrl+C"] {
            assert_eq!(ready("exec_session", &json!({ "session_id": "e", "input": key }).to_string()).args, json!({ "session_id": "e", "terminate": true }), "{key:?}");
        }
        assert_eq!(ready("exec_session", r#"{"session_id":"e","input":"c\n"}"#).args["input"], "c\n");
        let git = [json!({ "type": "function", "function": { "name": "git", "parameters": { "type": "object", "properties": { "action": { "type": "string" }, "path": { "type": "string" } }, "required": ["action"] } } })];
        for (name, action) in [("git_status", "status"), ("git_diff", "diff"), ("GitLog", "log"), ("git_show", "show")] {
            let p = prepare(&git, name, r#"{"path":"src"}"#, false);
            assert_eq!((p.name.as_str(), p.error, p.args), ("git", None, json!({ "action": action, "path": "src" })), "{name}");
        }
        assert_eq!(prepare(&git, "git_diff", r#"{"action":"log"}"#, false).args["action"], "log");
        assert!(prepare(&git, "git", "{}", false).error.is_some());
        assert_eq!(ready("Grep", r#"{"pattern":"a.*b","-U":true}"#).args["multiline"], json!(true));
    }

    #[test]
    fn other_clis_calls_are_understood() {
        let p = ready("Read", r#"{"file_path":"a.rs","offset":"10","limit":"5"}"#);
        assert_eq!((p.name.as_str(), &p.args), ("read_file", &json!({ "path": "a.rs", "offset": 10, "limit": 5 })));
        let p = ready("Bash", r#"{"command":"ls","timeout":120000,"run_in_background":true,"description":"x"}"#);
        assert_eq!((p.name.as_str(), p.args.get("timeout").or(p.args.get("yield_time_ms")), &p.args["background"]), ("exec", None, &json!(true)));
        // Another CLI's time limit is how long to wait, not when to kill.
        for (args, wait) in [(json!({ "timeout": 300_000 }), 300_000), (json!({ "timeoutMs": 5000 }), 5_000), (json!({ "timeout_ms": "30000" }), 30_000), (json!({ "timeout": 60 }), 60_000), (json!({ "timeout": 5000 }), 5_000), (json!({ "timeout": 900 }), 600_000), (json!({ "timeout_seconds": 90 }), 90_000), (json!({ "timeout": 3_600_000 }), 600_000), (json!({ "timeout": 5, "yield_time_ms": 7 }), 7)] {
            let mut args = args;
            args["command"] = json!("npm run build");
            assert_eq!(ready("Bash", &args.to_string()).args, json!({ "command": "npm run build", "yield_time_ms": wait }));
        }
        assert_eq!(ready("exec", r#"{"command":"x","max_runtime":7200}"#).args["max_runtime"], json!(7200));
        let p = ready("functions.exec", r#"{"cmd":["bash","-lc","ls -la"]}"#);
        assert_eq!((&p.args["command"], &p.args["shell"]), (&json!("ls -la"), &json!("bash")));
        let p = ready("str_replace", r#"{"path":"a","old_str":"x","new_str":"y","replaceAll":"true"}"#);
        assert_eq!(p.args, json!({ "path": "a", "old_text": "x", "new_text": "y", "replace_all": true }));
        let p = ready("update_plan", r#"{"plan":[{"step":"Read","status":"completed"}]}"#);
        assert_eq!((p.name.as_str(), &p.args["todos"][0]["content"]), ("todo_write", &json!("Read")));
        let p = ready("Grep", r#"{"pattern":"x","-i":true,"-C":2,"include":"*.rs"}"#);
        assert_eq!(p.args["case_insensitive"], true);
        assert_eq!((&p.args["context_before"], &p.args["glob"]), (&json!(2), &json!("*.rs")));
        assert_eq!(ready("KillShell", r#"{"shell_id":"exec-1"}"#).args, json!({ "session_id": "exec-1", "terminate": true }));
        let p = ready("read_file", r#"{"path":"a","start_line":5,"end_line":9}"#);
        assert_eq!((&p.args["offset"], &p.args["limit"]), (&json!(5), &json!(5)));
    }

    #[test]
    fn a_command_given_as_words_keeps_them() {
        let run = |words: Value| {
            let p = ready("shell", &json!({ "command": words }).to_string());
            (p.args["command"].as_str().unwrap_or_default().to_string(), p.args.get("shell").and_then(Value::as_str).unwrap_or("").to_string())
        };
        let to = |command: &str, shell: &str| (command.to_string(), shell.to_string());
        for (words, want) in [
            (json!(["bash", "-lc", "ls -la && echo \"a b\""]), to("ls -la && echo \"a b\"", "bash")),
            (json!(["bash", "run.sh", "A", "b c"]), to("bash run.sh A 'b c'", "bash")),
            (json!(["bash", "-c", "echo $0 $1", "x", "y"]), to("bash -c 'echo $0 $1' x y", "bash")),
            (json!(["cmd", "/c", "dir", "/b"]), to("dir /b", "cmd")),
            (json!(["cmd.exe", "/d", "/c", "type", "a b.txt"]), to("type \"a b.txt\"", "cmd")),
            (json!(["powershell", "-NoProfile", "-Command", "Get-Date", "-Format o"]), to("Get-Date -Format o", "powershell")),
            (json!(["powershell.exe", "-ExecutionPolicy", "Bypass", "Get-ChildItem | select -First 3"]), to("Get-ChildItem | select -First 3", "powershell")),
        ] {
            assert_eq!(run(words.clone()), want, "{words}");
            // Some write the list as text.
            assert_eq!(run(json!(words.to_string())), want, "{words}");
        }
        if super::super::shell_env::shells().bash.is_some() {
            for (words, want) in [
                (json!(["rm", "-rf", "my dir"]), to("rm -rf 'my dir'", "")),
                (json!(["git", "commit", "-m", "it's done; \"$HOME\""]), to(r#"git commit -m 'it'\''s done; "$HOME"'"#, "")),
                (json!(["echo", "note; touch made-by-data.txt"]), to("echo 'note; touch made-by-data.txt'", "")),
                (json!(["ls", "&&", "wc", "-l", 3]), to("ls && wc -l 3", "")),
                (json!(["Get-ChildItem", "-Path", "a b"]), to("Get-ChildItem -Path 'a b'", "powershell")),
                (json!(["powershell", "-File", "x.ps1", "-Name", "a b"]), to("powershell -File x.ps1 -Name 'a b'", "bash")),
                (json!(["cd web", "npm test"]), to("cd web\nnpm test", "")),
            ] {
                assert_eq!(run(words.clone()), want, "{words}");
            }
        }
        // A command that is text stays as it is.
        for c in ["[ -f a ] && ls", "[[ a == b ]]", "[\"a\" = b ]"] {
            assert_eq!(run(json!(c)), to(c, ""));
        }
        let p = ready("run_shell_command", r#"{"command":"pwd","dir_path":"web"}"#);
        assert_eq!(p.args, json!({ "command": "pwd", "working_dir": "web" }));
    }

    /// Whoever judges a call and the shell that runs it read the same command.
    #[test]
    fn a_command_stands_under_one_name() {
        for nothing in ["\"\"", "\" \"", "[]", "[\"\"]", "{}", "null", "[{}]"] {
            let p = ready("exec", &format!(r#"{{"command":{nothing},"cmd":"git reset --hard","working_dir":{nothing},"workdir":"web"}}"#));
            assert_eq!(p.args, json!({ "command": "git reset --hard", "working_dir": "web" }), "{nothing}");
        }
        // What `command` says counts, also when it is no text yet.
        let p = ready("exec", r#"{"command":["ls -la"],"cmd":"git push"}"#);
        assert_eq!(p.args["command"], "ls -la");
        assert_eq!(ready("exec", r#"{"cmd":"ls","workdir":"web"}"#).args, json!({ "command": "ls", "working_dir": "web" }));
    }

    #[test]
    fn a_search_with_a_regex_is_grep() {
        let p = ready("search_files", r#"{"path":".","regex":"not_in_any_file","file_pattern":"*.sh"}"#);
        assert_eq!((p.name.as_str(), &p.args), ("grep", &json!({ "path": ".", "pattern": "not_in_any_file", "glob": "*.sh" })));
        assert_eq!(ready("search_files", r#"{"path":"src","pattern":"*.rs"}"#).name, "find_files");
    }

    #[test]
    fn former_tools_go_on_as_others() {
        assert_eq!(ready("list_exec_sessions", "{}"), Prepared { name: "exec_session".into(), args: json!({ "action": "list" }), error: None });
        assert_eq!(ready("history_search", r#"{"query":"x","limit":3}"#).name, "search_sessions");
        let rg = |args: Value| {
            let p = ready("rg", &json!({ "args": args }).to_string());
            (p.name, p.args)
        };
        let to = |name: &str, args: Value| (name.to_string(), args);
        assert_eq!(rg(json!(["-n", "TODO", "src"])), to("grep", json!({ "pattern": "TODO", "path": "src" })));
        assert_eq!(rg(json!(["-ni", "-C2", "-g", "*.rs", "--glob=!x.rs", "-t", "py", "-e", "-x"])), to("grep", json!({ "pattern": "-x", "case_insensitive": true, "context_before": 2, "context_after": 2, "glob": "*.rs,!x.rs", "type": "py" })));
        assert_eq!(rg(json!("TODO x")), to("grep", json!({ "pattern": "TODO x" })));
        assert_eq!(rg(json!("[\"-l\",\"--\",\"-v\"]")), to("grep", json!({ "pattern": "-v", "output_mode": "files_with_matches" })));
        assert_eq!(rg(json!(["--files", "-g", "*.md", "docs"])), to("find_files", json!({ "glob": "*.md", "path": "docs" })));
        // Several patterns: a line with any of them.
        assert_eq!(rg(json!(["-n", "-e", "TODO", "-e", "FIXME|XXX", "--regexp=^a", "src"])), to("grep", json!({ "pattern": "(?:TODO)|(?:FIXME|XXX)|(?:^a)", "path": "src" })));
        let (_, plain) = rg(json!(["-e", "a.b(", "-e", "c||d", "-F", "-i"]));
        assert_eq!(plain, json!({ "pattern": r"(?:a\.b\()|(?:c[|][|]d)", "case_insensitive": true }));
        let re = regex::Regex::new(plain["pattern"].as_str().unwrap()).unwrap();
        assert!(re.is_match("x a.b(1)") && re.is_match("if c||d") && !re.is_match("aXb(") && !re.is_match("c"));
        assert_eq!(rg(json!(["-F", "-e", "a.b("])), to("grep", json!({ "pattern": "a.b(", "fixed_strings": true })));
        // More than grep can do, or a pattern ripgrep has something to say about:
        // it runs as it is.
        for more in [json!(["-o", "x"]), json!(["x", "a", "b"]), json!(["--replace", "y", "x"]), json!(["-e", "x", "-e", "f("]), json!(["-e", "x", "-e", "y", "a", "b"])] {
            assert_eq!(rg(more.clone()), to("rg", json!({ "args": more })));
        }
        assert_eq!(ready("rg", r#"{"pattern":"x"}"#).name, "grep");
        assert!(prepare(&[], "rg", r#"{"args":["x"]}"#, false).error.is_some(), "not where searching is not allowed");
    }

    #[test]
    fn several_edits_in_one_call_are_a_patch() {
        let p = ready("MultiEdit", r#"{"file_path":"a.rs","edits":[{"old_string":"x","new_string":"y"},{"oldText":"b","newText":"","replace_all":"true"}]}"#);
        assert_eq!(p.name, "apply_patch");
        assert_eq!(p.args["edits"], json!([{ "path": "a.rs", "action": "replace", "old_text": "x", "new_text": "y" }, { "path": "a.rs", "action": "replace", "old_text": "b", "new_text": "", "replace_all": true }]));
        let p = ready("apply_patch", r#"{"changes":[{"path":"C:\temp\new.rs","new_text":"x"},{"path":"b","new_path":"c"}]}"#);
        assert_eq!(p.args["edits"], json!([{ "path": "C:\\temp\\new.rs", "action": "create", "new_text": "x" }, { "path": "b", "action": "move", "new_path": "c" }]));
        let p = ready("apply_patch", r#"{"path":"a","old_text":"x","new_text":"y"}"#);
        assert_eq!(p.args, json!({ "edits": [{ "path": "a", "action": "replace", "old_text": "x", "new_text": "y" }] }));
        let p = ready("apply_patch", r#"{"path":"a","action":"delete","dry_run":"true"}"#);
        assert_eq!(p.args, json!({ "edits": [{ "path": "a", "action": "delete" }], "dry_run": true }));
        let few: Vec<Value> = defs().into_iter().filter(|d| d["function"]["name"] != "apply_patch").collect();
        assert!(prepare(&few, "edit_file", r#"{"path":"a","edits":[{"old_text":"x","new_text":"y"}]}"#, false).error.unwrap().contains("one change per call"));
        assert!(!prepare(&few, "write_file", "{\"path\": \"a", true).error.unwrap().contains("apply_patch"));
    }

    #[test]
    fn the_editor_with_commands_is_four_tools() {
        let p = ready("str_replace_editor", r#"{"command":"view","path":"a","view_range":[5,9]}"#);
        assert_eq!((p.name.as_str(), &p.args), ("read_file", &json!({ "path": "a", "offset": 5, "limit": 5 })));
        assert_eq!(ready("str_replace_editor", r#"{"command":"view","path":"a","view_range":[5,-1]}"#).args, json!({ "path": "a", "offset": 5 }));
        assert_eq!(ready("str_replace_based_edit_tool", r#"{"command":"create","path":"a","file_text":"x"}"#).args, json!({ "path": "a", "content": "x" }));
        assert_eq!(ready("str_replace_editor", r#"{"command":"str_replace","path":"a","old_str":"x"}"#).args, json!({ "path": "a", "old_text": "x", "new_text": "" }));
        let p = ready("str_replace_editor", r#"{"command":"insert","path":"a","insert_line":2,"new_str":"x\ny"}"#);
        assert!(p.name == "apply_patch" && p.args["patch"].as_str().unwrap().contains("@@ -2,0 +2,1 @@\n+x\n+y\n"), "{p:?}");
        assert!(prepare(&defs(), "str_replace_editor", r#"{"command":"undo_edit","path":"a"}"#, false).error.is_some());
    }

    #[test]
    fn a_kept_text_is_confirmed_without_sending_it_again() {
        assert_eq!(ready("write_file", r#"{"path":"a","confirm":"true"}"#).args["confirm"], true);
        assert!(prepare(&defs(), "write_file", r#"{"path":"a","confirm":false}"#, false).error.unwrap().contains("'content'"));
    }

    #[test]
    fn a_patch_through_the_shell_is_a_patch() {
        let patch = "*** Begin Patch\n*** Delete File: src/main.rs\n*** End Patch";
        let call = |args: Value| prepare(&defs(), "shell", &args.to_string(), false);
        let heredoc = format!("apply_patch <<'EOF'\n{patch}\nEOF");
        let p = call(json!({ "command": heredoc }));
        assert_eq!((p.name.as_str(), &p.args, &p.error), ("apply_patch", &json!({ "patch": patch }), &None));
        assert_eq!(call(json!({ "command": ["apply_patch", patch] })).name, "apply_patch");
        assert_eq!(call(json!({ "command": ["bash", "-lc", heredoc], "workdir": "web" })).args, json!({ "patch": patch, "working_dir": "web" }));
        assert_eq!(call(json!({ "command": format!("cd app && {heredoc}"), "workdir": "web" })).args["working_dir"], json!(std::path::Path::new("web").join("app").to_string_lossy()));
        // Nothing is dropped without a word, and no way around a missing tool.
        assert!(call(json!({ "command": format!("{heredoc}\ncargo test") })).error.unwrap().contains("something else"));
        let few: Vec<Value> = defs().into_iter().filter(|d| d["function"]["name"] != "apply_patch").collect();
        let p = prepare(&few, "exec", &json!({ "command": heredoc }).to_string(), false);
        assert!(p.name == "exec" && p.error.unwrap().contains("not available here"));
    }

    #[test]
    fn broken_json_is_read() {
        let v = |s: &str| match parse_args(s) {
            Parsed::Good(v) | Parsed::Mended(v) => v,
            other => panic!("{s}: {other:?}"),
        };
        assert_eq!(v(""), json!({}));
        assert_eq!(v("{'path': 'a.txt', force: True,}"), json!({ "path": "a.txt", "force": true }));
        assert_eq!(v("```json\n{\"path\": \"a\"}\n```"), json!({ "path": "a" }));
        assert_eq!(v("\"{\\\"path\\\": \\\"a\\\"}\""), json!({ "path": "a" }));
        assert_eq!(v("{\"content\": \"line 1\nline \"two\" here\", \"path\": \"a\"}"), json!({ "content": "line 1\nline \"two\" here", "path": "a" }));
        assert_eq!(v(r#"{"path": "C:\Users\PC\x.rs"}"#), json!({ "path": "C:\\Users\\PC\\x.rs" }));
        assert_eq!(v(r#"{"a": [1, 2,], "b": null /* why */}"#), json!({ "a": [1, 2], "b": null }));
        assert!(matches!(parse_args("hello there"), Parsed::CutOff | Parsed::Broken(_) | Parsed::Mended(_)));
        assert_eq!(v("{'text': 'it's fine', 'n': 1}"), json!({ "text": "it's fine", "n": 1 }));
        assert_eq!(v(r#"{path: "a", note: "x"}}"#), json!({ "path": "a", "note": "x" }));
        assert_eq!(v("{\"path\": \"a\",}</tool_call><|im_end|>"), json!({ "path": "a" }));
        // Behind an answer there may be more.
        assert_eq!(parse_loosely("{\"done\": true,} That is all."), Parsed::Mended(json!({ "done": true })));
    }

    /// A text with plain quotes in it is read as it was meant, or not at all.
    #[test]
    fn a_text_does_not_end_at_a_quote_inside_of_it() {
        for (raw, content) in [
            (r#"{"path":"q.py","content":"import sys\nprint("hi", end="")\n"}"#, "import sys\nprint(\"hi\", end=\"\")\n"),
            (r#"{"path":"q.py","content":"node -e "console.log({a: "x", b: 1})""}"#, "node -e \"console.log({a: \"x\", b: 1})\""),
            (r#"{'path': 'q.py', 'content': 'print('hi', end='')'}"#, "print('hi', end='')"),
        ] {
            assert_eq!(ready("write_file", raw).args, json!({ "path": "q.py", "content": content }), "{raw}");
        }
        let p = ready("edit_file", r#"{"path":"q.js","old_text":"x","new_text":"const cfg = { host: "localhost", port: 80 }"}"#);
        assert_eq!(p.args["new_text"], "const cfg = { host: \"localhost\", port: 80 }");
        for (tool, raw) in [
            ("write_file", r#"{"path":"q.js","content":"module.exports = { name: "shop", version: "1.0" };\n"}"#),
            ("write_file", r#"{path: "q.js", content: "module.exports = { name: "shop", version: "1.0" };\n"}"#),
            ("write_file", r#"{"path":"a.md","content":"add "name": "x", "version": "1" to package.json"}"#),
            ("write_file", r#"{"path":"a.json","content":"{"name": "x", "version": 1}"}"#),
            ("write_file", r#"{"path":"a.py","content":"f("x", "y", "z")"}"#),
            ("edit_file", r#"{"path":"q.js","old_text":"x","new_text":"const cfg = { host: "localhost" };"}"#),
            ("exec", r#"{"command":"git commit -m "x", yield_time_ms: 5}"#),
            ("exec", r#"{"command":"git commit -m "x", "yield_time_ms": 5}"#),
            // Two calls that ran together.
            ("read_file", r#"{"path":"p.js"}{"path":"cs.md"}"#),
        ] {
            let e = prepare(&defs(), tool, raw, false).error.unwrap_or_else(|| panic!("{raw}"));
            assert!(e.contains("not valid JSON") && e.contains("Nothing was run"), "{raw}: {e}");
        }
    }

    /// A model stuck on brackets: every level takes some of the stack, and an
    /// overflow ends the program.
    #[test]
    fn brackets_without_end_are_only_broken() {
        let read = || {
            for deep in ["[".repeat(200_000), "{\"a\":".repeat(200_000), format!("{{\"todos\":{}", "[{\"a\":".repeat(100_000))] {
                assert!(matches!(parse_args(&deep), Parsed::Broken(_)));
            }
            let nested = format!("{{'a': {}1{}}}", "[".repeat(60), "]".repeat(60));
            assert!(matches!(parse_args(&nested), Parsed::Mended(_)));
        };
        std::thread::Builder::new().stack_size(1 << 20).spawn(read).unwrap().join().unwrap();
    }

    #[test]
    fn paths_with_swallowed_backslashes() {
        let p = ready("read_file", "{\"path\": \"C:\\temp\\new\\a.txt\"}");
        assert_eq!(p.args["path"], "C:\\temp\\new\\a.txt");
        assert_eq!(ready("read_file", "{\"path\": \"src/a.rs\\n\"}").args["path"], "src/a.rs");
    }

    #[test]
    fn cut_off_calls_do_not_run() {
        let p = prepare(&defs(), "write_file", "{\"path\": \"a.rs\", \"content\": \"fn main() {\\n    let x", true);
        let e = p.error.unwrap();
        assert!(e.contains("cut off") && e.contains("output limit") && e.contains("in parts"), "{e}");
        assert!(prepare(&defs(), "read_file", "{\"path\": ", false).error.unwrap().contains("cut off"));
        // Complete apart from the last brace still counts as cut: the text may go on.
        assert!(prepare(&defs(), "write_file", "{\"path\": \"a\", \"content\": \"x\"", false).error.is_some());
    }

    #[test]
    fn errors_say_what_to_send() {
        let p = prepare(&defs(), "write_file", "{\"path\": \"a\"}", false);
        assert_eq!(p.error.unwrap(), "Error: write_file was called without 'content' (string: The content). Arguments sent: path.");
        let e = prepare(&defs(), "read_fil", "{}", false).error.unwrap();
        assert!(e.contains("no tool 'read_fil'") && e.contains("Did you mean 'read_file'"), "{e}");
        assert!(prepare(&defs(), "web_search", "{\"query\":\"x\"}", false).error.unwrap().contains("Available: read_file"));
    }
}
