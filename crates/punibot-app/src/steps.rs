//! A tool call in plain words: core sends `name("argument")` (see
//! `punibot_core::tools::format_tool_hint`); the chat shows what is being
//! done and to what, "Đọc tệp · app.rs", with the call itself in the tooltip.

use crate::tr_table;

tr_table! {
    pub struct StepsTr ("steps") {
        read: "Đọc tệp", "Read";
        write: "Ghi tệp", "Write";
        edit: "Sửa tệp", "Edit";
        patch: "Sửa nhiều tệp", "Patch files";
        list: "Xem thư mục", "List folder";
        find: "Tìm tệp", "Find files";
        grep: "Tìm trong tệp", "Search files";
        code_search: "Tìm trong mã", "Search code";
        lsp: "Tra mã nguồn", "Look up code";
        git: "Git", "Git";
        run: "Chạy lệnh", "Run";
        session: "Lệnh đang chạy", "Running command";
        web_search: "Tìm trên web", "Search the web";
        web_fetch: "Mở trang", "Open page";
        memory: "Ghi nhớ", "Remember";
        todos: "Cập nhật việc cần làm", "Update tasks";
        spawn: "Giao cho trợ lý phụ", "Delegate";
        skill: "Dùng skill", "Use skill";
        coding_agent: "Nhờ CLI lập trình", "Ask a coding CLI";
        message: "Gửi tin", "Send message";
        cron: "Lịch hẹn", "Schedule";
        speech: "Tạo giọng nói", "Make speech";
        image: "Tạo ảnh", "Make image";
        search_chats: "Tìm trong chat cũ", "Search chats";
        read_chat: "Đọc chat", "Read chat";
        chat_send: "Nhắn sang chat khác", "Message another chat";
        island: "Dynamic Island", "Dynamic Island";
        goal: "Mục tiêu", "Goal";
        my: "Xem thiết lập", "Check settings";
        find_tool: "Tìm công cụ", "Find a tool";
        use_tool: "Dùng công cụ", "Use tool";
        verify: "Kiểm tra", "Check";
        doc: "Đọc tài liệu", "Read document";
        digest_lead: "Đã {x}", "{x}";
        explored_one: "xem {n} mục", "explored {n} item";
        explored_many: "xem {n} mục", "explored {n} items";
        ran_one: "chạy {n} lệnh", "ran {n} command";
        ran_many: "chạy {n} lệnh", "ran {n} commands";
        changed_one: "sửa {n} tệp", "changed {n} file";
        changed_many: "sửa {n} tệp", "changed {n} files";
        other_one: "{n} bước khác", "{n} other step";
        other_many: "{n} bước khác", "{n} other steps";
    }
}

/// What kind of work a step is, for the summary of a group of steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Looking: files, folders, searches, pages.
    Explore,
    /// Running a command.
    Run,
    /// Changing files.
    Change,
    Other,
}

/// How many different files the changing steps among `calls` (name, hint,
/// done) really changed: failed edits do not count, nor a second edit of
/// the same file; a patch counts once.
pub fn changed_files<'a>(calls: impl Iterator<Item = (&'a str, &'a str, bool)>, t: &StepsTr) -> usize {
    let mut files: Vec<String> = Vec::new();
    for (name, hint, done) in calls {
        if done && kind(name) == Kind::Change {
            let target = describe(name, hint, t).target;
            let key = if target.is_empty() { format!("{name}:{}", files.len()) } else { target };
            if !files.contains(&key) {
                files.push(key);
            }
        }
    }
    files.len()
}

pub fn kind(name: &str) -> Kind {
    match name {
        "read_file" | "list_dir" | "find_files" | "grep" | "rg" | "code_search" | "lsp" | "git" | "web_search" | "web_fetch" | "search_sessions" | "history_search" | "read_session" | "tool_search" => Kind::Explore,
        "exec" | "shell" | "exec_session" | "list_exec_sessions" | "verify" => Kind::Run,
        "write_file" | "edit_file" | "apply_patch" => Kind::Change,
        n if n.contains("pdf") || n.contains("doc") => Kind::Explore,
        _ => Kind::Other,
    }
}

/// One sentence for a finished group of steps, by kind and in the past
/// tense: "Đã xem 5 mục, chạy 2 lệnh, sửa 3 tệp" / "Explored 5 items, ran 2
/// commands, changed 3 files". `changed_files` is how many files were
/// really changed (see `changed_files`); kinds with nothing are left out.
pub fn digest(tools: &[&str], changed_files: usize, t: &StepsTr) -> String {
    let count = |k: Kind| tools.iter().filter(|n| kind(n) == k).count();
    let changed = changed_files;
    let parts: Vec<String> = [
        (count(Kind::Explore), t.explored_one, t.explored_many),
        (count(Kind::Run), t.ran_one, t.ran_many),
        (changed, t.changed_one, t.changed_many),
        (count(Kind::Other), t.other_one, t.other_many),
    ]
    .iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| if *n == 1 { one } else { many }.replace("{n}", &n.to_string()))
    .collect();
    if parts.is_empty() {
        return String::new();
    }
    let line = t.digest_lead.replace("{x}", &parts.join(", "));
    let mut chars = line.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// What a step does (`verb`) and to what (`target`, may be empty);
/// `code` when the target reads best in a monospace face (commands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub verb: String,
    pub target: String,
    pub code: bool,
}

/// The argument of `name("argument")`, or `None` when `hint` is free text
/// (live progress of a coding CLI) or just the name.
fn argument<'a>(name: &str, hint: &'a str) -> Option<&'a str> {
    let rest = hint.strip_prefix(name)?.strip_prefix("(\"")?;
    // Long hints are cut with "…" and lose their closing `")`.
    Some(rest.strip_suffix("\")").unwrap_or(rest))
}

/// The last part of a path, so a row says `app.rs`, not the whole folder.
fn file_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).unwrap_or(path)
}

/// `https://www.example.com/a/b?x` → `example.com/a/b`.
fn short_url(url: &str) -> String {
    let no_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let no_query = no_scheme.split(['?', '#']).next().unwrap_or(no_scheme);
    no_query.strip_prefix("www.").unwrap_or(no_query).trim_end_matches('/').to_string()
}

/// MCP tools are `mcp_<server>_<tool>`: "server · tool words".
fn mcp_label(name: &str) -> String {
    let rest = name.strip_prefix("mcp_").unwrap_or(name);
    match rest.split_once('_') {
        Some((server, tool)) => format!("{server} · {}", tool.replace('_', " ")),
        None => rest.replace('_', " "),
    }
}

pub fn describe(name: &str, hint: &str, t: &StepsTr) -> Step {
    let arg = argument(name, hint);
    // A hint in another form (older events, live progress) is the target itself.
    let target = arg.unwrap_or(if hint == name { "" } else { hint }).trim();
    let step = |verb: &str, target: String, code: bool| Step { verb: verb.to_string(), target, code };
    let file = |verb: &str| step(verb, file_name(target).to_string(), false);
    match name {
        "read_file" => file(t.read),
        "write_file" => file(t.write),
        "edit_file" => file(t.edit),
        "apply_patch" => step(t.patch, String::new(), false),
        "list_dir" => file(t.list),
        "find_files" => step(t.find, target.to_string(), true),
        "grep" | "rg" => step(t.grep, target.to_string(), true),
        "code_search" => step(t.code_search, target.to_string(), false),
        "lsp" => step(t.lsp, target.to_string(), false),
        "git" => step(t.git, target.to_string(), false),
        "exec" | "shell" => step(t.run, target.to_string(), true),
        "exec_session" | "list_exec_sessions" => step(t.session, target.to_string(), false),
        "web_search" => step(t.web_search, target.to_string(), false),
        "web_fetch" => step(t.web_fetch, short_url(target), false),
        "memory" => step(t.memory, target.to_string(), false),
        "todo_write" => step(t.todos, String::new(), false),
        "spawn" => step(t.spawn, target.to_string(), false),
        "skill" => step(t.skill, target.to_string(), false),
        "coding_agent" => step(t.coding_agent, target.to_string(), false),
        "message" => step(t.message, target.to_string(), false),
        "cron" => step(t.cron, target.to_string(), false),
        "text_to_speech" => step(t.speech, target.to_string(), false),
        "generate_image" => step(t.image, target.to_string(), false),
        "search_sessions" | "history_search" => step(t.search_chats, target.to_string(), false),
        "read_session" => step(t.read_chat, target.to_string(), false),
        "send_session_message" => step(t.chat_send, target.to_string(), false),
        "island" => step(t.island, target.to_string(), false),
        "create_goal" | "update_goal" => step(t.goal, target.to_string(), false),
        "my" => step(t.my, target.to_string(), false),
        "tool_search" => step(t.find_tool, target.to_string(), false),
        // `call_tool` runs a tool found by `tool_search`: named as that tool.
        "call_tool" if target.starts_with("mcp_") => step(&mcp_label(target), String::new(), false),
        "call_tool" => step(t.use_tool, target.to_string(), false),
        "verify" => step(t.verify, target.to_string(), true),
        n if n.starts_with("mcp_") => step(&mcp_label(n), target.to_string(), false),
        n if n.contains("pdf") || n.contains("doc") => file(t.doc),
        // A tool PUNI does not know by name: its name in words.
        _ => step(&name.replace('_', " "), target.to_string(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vi(name: &str, hint: &str) -> (String, String, bool) {
        let s = describe(name, hint, &StepsTr::VI);
        (s.verb, s.target, s.code)
    }

    #[test]
    fn calls_read_as_what_they_do() {
        assert_eq!(vi("read_file", r#"read_file("C:\dev\app\src\app.rs")"#), ("Đọc tệp".into(), "app.rs".into(), false));
        assert_eq!(vi("exec", r#"exec("cargo test -p punibot")"#), ("Chạy lệnh".into(), "cargo test -p punibot".into(), true));
        assert_eq!(vi("web_fetch", r#"web_fetch("https://www.vnexpress.net/so-hoa/?x=1")"#), ("Mở trang".into(), "vnexpress.net/so-hoa".into(), false));
        assert_eq!(vi("web_search", r#"web_search("tin công nghệ hôm nay")"#).1, "tin công nghệ hôm nay");
        assert_eq!(vi("list_dir", r#"list_dir("C:/dev/app/")"#).1, "app");
        assert_eq!(vi("todo_write", "todo_write").0, "Cập nhật việc cần làm");
        assert_eq!(vi("mcp_github_create_issue", r#"mcp_github_create_issue("Bug")"#), ("github · create issue".into(), "Bug".into(), false));
        let en = describe("exec", "exec", &StepsTr::EN);
        assert_eq!((en.verb.as_str(), en.target.as_str()), ("Run", ""));
    }

    #[test]
    fn a_group_of_steps_is_summed_up_by_kind() {
        let tools = ["read_file", "grep", "exec", "edit_file", "edit_file", "todo_write"];
        assert_eq!(digest(&tools, 1, &StepsTr::VI), "Đã xem 2 mục, chạy 1 lệnh, sửa 1 tệp, 1 bước khác");
        assert_eq!(digest(&tools, 2, &StepsTr::EN), "Explored 2 items, ran 1 command, changed 2 files, 1 other step");
        // Two edits of one file, and a failed one, change one file.
        let calls = [("edit_file", r#"edit_file("src/a.rs")"#, true), ("edit_file", r#"edit_file("src/a.rs")"#, true), ("write_file", r#"write_file("b.rs")"#, false)];
        assert_eq!(changed_files(calls.into_iter(), &StepsTr::VI), 1);
        assert_eq!(vi("call_tool", r#"call_tool("mcp_github_create_issue")"#).0, "github · create issue");
        assert_eq!(digest(&["web_search"], 0, &StepsTr::EN), "Explored 1 item");
        assert_eq!(digest(&[], 0, &StepsTr::VI), "");
    }

    #[test]
    fn cut_hints_and_free_text_keep_their_words() {
        // A hint cut at 80 characters ends in "…" without the closing `")`.
        assert_eq!(vi("exec", "exec(\"npm run build && npm te…").1, "npm run build && npm te…");
        // Live progress of a coding CLI is plain text.
        assert_eq!(vi("coding_agent", "Đang sửa src/app.rs").1, "Đang sửa src/app.rs");
        assert_eq!(vi("some_new_tool", r#"some_new_tool("x")"#), ("some new tool".into(), "x".into(), false));
        assert_eq!(vi("some_new_tool", "some_new_tool"), ("some new tool".into(), String::new(), false));
        // Older events carry the bare argument.
        assert_eq!(vi("web_fetch", "https://genk.vn").1, "genk.vn");
        assert_eq!(vi("read_file", "").1, "");
    }
}
