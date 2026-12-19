//! What models get wrong in a tool call, put right before it runs: the name of
//! another CLI's tool (`Bash`, `Read`, `str_replace`), broken JSON, argument
//! names (`file_path`, `old_string`) and types ("5" for 5, a list sent as a
//! string). What cannot be repaired gets an answer that says what to send.
//!
//! A call cut off in the middle (output limit) is never run: half a file would
//! be written.

use serde_json::{json, Map, Value};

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

/// Reads tool arguments, however badly written.
pub fn parse_args(raw: &str) -> Parsed {
    let t = raw.trim().trim_start_matches('\u{feff}');
    if t.is_empty() || t == "null" || t == "\"\"" {
        return Parsed::Good(json!({}));
    }
    match serde_json::from_str::<Value>(t) {
        // Encoded twice.
        Ok(Value::String(inner)) => {
            return match parse_args(&inner) {
                Parsed::Good(v) => Parsed::Mended(v),
                other => other,
            }
        }
        Ok(v) => return Parsed::Good(v),
        Err(_) => {}
    }
    // Fences and chatter around the object.
    let from = t.find(['{', '[']).unwrap_or(0);
    let mut p = Lenient { chars: t[from..].chars().collect(), at: 0, cut: false };
    match p.value() {
        Some(v) if p.cut => {
            let _ = v;
            Parsed::CutOff
        }
        Some(v) if v.is_object() || v.is_array() => Parsed::Mended(v),
        _ if p.cut => Parsed::CutOff,
        _ => Parsed::Broken(serde_json::from_str::<Value>(t).err().map(|e| e.to_string()).unwrap_or_default()),
    }
}

/// Recursive descent over almost-JSON: single quotes, bare keys, trailing
/// commas, comments, `True`/`None`, raw line breaks and wrong escapes in
/// strings. Notes when the text ended too early.
struct Lenient {
    chars: Vec<char>,
    at: usize,
    cut: bool,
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

    fn value(&mut self) -> Option<Value> {
        self.space();
        match self.peek() {
            None => {
                self.cut = true;
                None
            }
            Some('{') => self.object(),
            Some('[') => self.array(),
            Some(q @ ('"' | '\'' | '“' | '”')) => self.string(q).map(Value::String),
            Some(_) => self.word(),
        }
    }

    fn object(&mut self) -> Option<Value> {
        self.at += 1;
        let mut m = Map::new();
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
                Some(q @ ('"' | '\'' | '“' | '”')) => self.string(q)?,
                _ => {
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
            let v = self.value();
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
            match self.value() {
                Some(v) => a.push(v),
                None if self.cut => return Some(Value::Array(a)),
                None => return None,
            }
            if self.cut {
                return Some(Value::Array(a));
            }
        }
    }

    /// What follows a quote that really ends a string.
    fn ends_here(&self, after: usize) -> bool {
        let rest = self.chars[after..].iter().copied().find(|c| !c.is_whitespace());
        matches!(rest, None | Some(',' | '}' | ']' | ':'))
    }

    fn string(&mut self, quote: char) -> Option<String> {
        self.at += 1;
        let closes = |c: char| c == quote || (matches!(quote, '“' | '”') && matches!(c, '“' | '”' | '"'));
        let mut out = String::new();
        while let Some(c) = self.peek() {
            self.at += 1;
            if closes(c) {
                // An unescaped quote inside the text is kept.
                if self.ends_here(self.at) {
                    return Some(out);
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
    ("grep", &["grep_search", "search_file_content", "ripgrep", "greptool", "search_text", "search_code", "search_in_files", "search"]),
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
    ("git", &["git_status", "git_diff", "git_log"]),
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
    let mcp = if names.contains(&"tool_search") { " Tools of MCP servers are found with tool_search and run with call_tool." } else { "" };
    format!("Error: there is no tool '{name}'.{hint} Available: {}.{mcp}", names.join(", "))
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
    ("exec", "command", &["cmd", "script", "code", "commands", "bash", "input", "shell_command", "commandline"]),
    ("exec", "working_dir", &["workdir", "cwd", "directory", "dir", "working_directory", "workingdir", "path"]),
    ("exec", "max_runtime", &["timeout_seconds", "timeout_s", "timeout_sec"]),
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
            // A list of files: the first one (the model sees that and asks for the rest).
            if let Some(first) = args.get("path").and_then(Value::as_array).and_then(|a| a.first()).cloned() {
                args.insert("path".into(), first);
            }
        }
        "exec" => {
            // A blank `command` beside a `cmd` would leave the shell running
            // `cmd` while every check read the blank one: one name only.
            for real in ["command", "working_dir"] {
                if args.get(real).and_then(Value::as_str).is_some_and(|v| v.trim().is_empty()) {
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
            // ["bash", "-lc", "ls"] or ["ls", "-la"]
            if let Some(a) = args.get("command").and_then(Value::as_array).cloned() {
                let words: Vec<String> = a.iter().filter_map(Value::as_str).map(str::to_string).collect();
                let shell = words.first().is_some_and(|w| matches!(w.to_lowercase().trim_end_matches(".exe"), "bash" | "sh" | "powershell" | "pwsh" | "cmd" | "zsh"));
                let text = if shell && words.len() >= 2 { words.last().cloned().unwrap_or_default() } else { words.join(" ") };
                args.insert("command".into(), json!(text));
                if shell && !args.contains_key("shell") {
                    if let Some(w) = words.first().filter(|w| matches!(w.as_str(), "bash" | "sh" | "cmd" | "cmd.exe")) {
                        args.insert("shell".into(), json!(w.trim_end_matches(".exe")));
                    }
                }
            }
            // Milliseconds where seconds are meant (Claude Code's Bash, Codex).
            for k in ["timeout", "max_runtime"] {
                if let Some(t) = num(args.get(k)).filter(|t| *t >= 10_000.0) {
                    args.insert(k.into(), json!((t / 1000.0).ceil() as u64));
                }
            }
            if let Some(t) = num(args.get("timeout_ms")).filter(|_| !args.contains_key("timeout") && !args.contains_key("max_runtime")) {
                args.insert("max_runtime".into(), json!((t / 1000.0).ceil().max(1.0) as u64));
            }
            if args.contains_key("timeout") && args.contains_key("max_runtime") {
                args.remove("timeout");
            }
            let background = ["run_in_background", "background", "is_background", "detach"].iter().any(|k| args.get(*k).is_some_and(|v| v == &json!(true) || v == &json!("true")));
            if background && !args.contains_key("yield_time_ms") {
                args.insert("yield_time_ms".into(), json!(1500));
            }
        }
        "grep" => {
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
            (Some(a), Some(b)) => Some(std::path::Path::new(a).join(b).to_string_lossy().into_owned()),
            (a, b) => b.or(a.map(str::to_string)),
        } {
            call["working_dir"] = json!(d);
        }
        return Prepared { name: "apply_patch".into(), args: call, error: None };
    };
    Prepared { name: "exec".into(), args, error: Some(error.into()) }
}

/// Makes a call ready to run. `cut_by_limit`: the reply ended at the output limit.
pub fn prepare(defs: &[Value], name: &str, raw_args: &str, cut_by_limit: bool) -> Prepared {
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
                "write_file" | "apply_patch" | "edit_file" => " Write long content in parts: first a file with the beginning, then apply_patch with action \"add\" to append each further part; keep every call under about 150 lines.",
                _ => " Send it again, shorter.",
            };
            (json!({}), Some(format!("Error: the call to {shown} was cut off {why}, so nothing was run.{how}")))
        }
        Parsed::Broken(e) => (json!({}), Some(format!("Error: the arguments of {shown} are not valid JSON ({e}). Nothing was run. Send the call again with one JSON object; escape quotes, backslashes and line breaks inside strings."))),
    };
    let Some(real) = real else {
        return Prepared { name: name.to_string(), args, error: Some(unknown_tool(defs, name)) };
    };
    if error.is_some() {
        return Prepared { name: real, args, error };
    }
    mend_args(defs, &real, &mut args);
    if let Some(patch) = args.get("command").and_then(Value::as_str).filter(|_| real == "exec").and_then(super::patch::in_command) {
        return from_shell(defs, patch, args);
    }
    // KillShell and friends end a session.
    if real == "exec_session" && plain(name).contains("kill") {
        args["terminate"] = json!(true);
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
            d("exec", json!({ "command": { "type": "string" }, "cmd": { "type": "string" }, "working_dir": { "type": "string" }, "timeout": { "type": "integer" }, "max_runtime": { "type": "integer" }, "shell": { "type": ["string", "null"] }, "yield_time_ms": { "type": ["integer", "null"] } }), json!([])),
            d("todo_write", json!({ "todos": { "type": "array", "items": { "type": "object" } } }), json!(["todos"])),
            d("grep", json!({ "pattern": { "type": "string" }, "path": { "type": "string" }, "glob": { "type": "string" }, "case_insensitive": { "type": "boolean" }, "context_before": { "type": "integer" }, "context_after": { "type": "integer" } }), json!(["pattern"])),
            d("rg", json!({ "args": { "type": "array", "items": { "type": "string" } } }), json!(["args"])),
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
    fn other_clis_calls_are_understood() {
        let p = ready("Read", r#"{"file_path":"a.rs","offset":"10","limit":"5"}"#);
        assert_eq!((p.name.as_str(), &p.args), ("read_file", &json!({ "path": "a.rs", "offset": 10, "limit": 5 })));
        let p = ready("Bash", r#"{"command":"ls","timeout":120000,"run_in_background":true,"description":"x"}"#);
        assert_eq!((p.name.as_str(), &p.args["timeout"], &p.args["yield_time_ms"]), ("exec", &json!(120), &json!(1500)));
        let p = ready("functions.exec", r#"{"cmd":["bash","-lc","ls -la"]}"#);
        assert_eq!((&p.args["command"], &p.args["shell"]), (&json!("ls -la"), &json!("bash")));
        let p = ready("str_replace", r#"{"path":"a","old_str":"x","new_str":"y","replaceAll":"true"}"#);
        assert_eq!(p.args, json!({ "path": "a", "old_text": "x", "new_text": "y", "replace_all": true }));
        let p = ready("update_plan", r#"{"plan":[{"step":"Read","status":"completed"}]}"#);
        assert_eq!((p.name.as_str(), &p.args["todos"][0]["content"]), ("todo_write", &json!("Read")));
        let p = ready("Grep", r#"{"pattern":"x","-i":true,"-C":2,"include":"*.rs"}"#);
        assert_eq!(p.args["case_insensitive"], true);
        assert_eq!((&p.args["context_before"], &p.args["glob"]), (&json!(2), &json!("*.rs")));
        assert_eq!(ready("rg", r#"{"args":"[\"-n\",\"TODO\"]"}"#).args["args"], json!(["-n", "TODO"]));
        assert_eq!(ready("rg", r#"{"args":"TODO"}"#).args["args"], json!(["TODO"]));
        assert_eq!(ready("KillShell", r#"{"shell_id":"exec-1"}"#).args, json!({ "session_id": "exec-1", "terminate": true }));
        let p = ready("read_file", r#"{"path":"a","start_line":5,"end_line":9}"#);
        assert_eq!((&p.args["offset"], &p.args["limit"]), (&json!(5), &json!(5)));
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
