//! Hooks: the user's own commands run before a tool call (`preTool`, may
//! block it), after it (`postTool`, may add notes to its result) and when a
//! turn ends (`stop`). Modelled on aizen's hooks and Claude Code's.
//!
//! Configured only in the user's `config.json` (`tools.coding.hooks`), never
//! from a repository, so a cloned project cannot run commands by itself:
//!
//! ```json
//! "hooks": {
//!   "preTool":  [{ "match": "exec", "run": "python C:/hooks/guard.py", "timeoutSecs": 30 }],
//!   "postTool": [{ "match": "write_file|edit_file|apply_patch", "run": "cargo fmt --quiet" }],
//!   "stop":     [{ "run": "msg * PUNI finished" }]
//! }
//! ```
//!
//! A hook gets JSON on stdin (in UTF-8, as what it prints is read: `event`,
//! `tool`, `args`, `cwd`, `session`, and `result`/`ok` after a call or
//! `final_text` at the end) and the variables `PUNI_HOOK_EVENT` /
//! `PUNI_HOOK_TOOL`. It answers with exit code 0 and
//! optionally JSON `{"decision": "allow"|"deny", "reason": "…", "context": "…"}`
//! (plain stdout counts as context), or exit code 2 to deny with stderr as the
//! reason. Other exit codes, timeouts and crashes are reported, not blocking.
//! A hook that ends with a program (`python guard.py`) ends with its code.
//! `PUNI_NO_HOOKS=1` turns them all off.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Hook {
    /// Tool names separated by `|`; `*` is a wildcard; empty matches every tool.
    #[serde(rename = "match")]
    pub matcher: String,
    /// The command, run by PowerShell in the working folder.
    pub run: String,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct HooksConfig {
    pub pre_tool: Vec<Hook>,
    pub post_tool: Vec<Hook>,
    pub stop: Vec<Hook>,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        self.pre_tool.is_empty() && self.post_tool.is_empty() && self.stop.is_empty()
    }
}

fn disabled() -> bool {
    std::env::var("PUNI_NO_HOOKS").is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

fn glob_match(pattern: &str, name: &str) -> bool {
    let p = pattern.trim();
    if !p.contains('*') {
        return p == name;
    }
    let parts: Vec<&str> = p.split('*').collect();
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

pub fn matches(hook: &Hook, tool: &str) -> bool {
    let m = hook.matcher.trim();
    m.is_empty() || m.split('|').any(|alt| glob_match(alt, tool))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// No opinion (the call goes ahead).
    None,
    Allow,
    Deny(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct HookOutcome {
    pub decision: Decision,
    pub context: String,
    /// The hook itself failed (bad exit code, timeout); reported, not blocking.
    pub error: Option<String>,
}

/// Reads a hook's answer.
pub fn interpret(code: Option<i32>, stdout: &str, stderr: &str) -> HookOutcome {
    let clip = |s: &str, n: usize| s.chars().take(n).collect::<String>();
    match code {
        Some(0) => {
            let out = stdout.trim();
            if let Ok(v) = serde_json::from_str::<Value>(out) {
                if v.is_object() {
                    let reason = clip(v.get("reason").and_then(Value::as_str).unwrap_or(""), 1000);
                    let decision = match v.get("decision").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().as_str() {
                        "allow" | "approve" => Decision::Allow,
                        "deny" | "block" => Decision::Deny(if reason.is_empty() { "denied".into() } else { reason }),
                        _ => Decision::None,
                    };
                    let context = clip(v.get("context").or_else(|| v.get("additional_context")).and_then(Value::as_str).unwrap_or(""), 4000);
                    return HookOutcome { decision, context, error: None };
                }
            }
            HookOutcome { decision: Decision::None, context: clip(out, 4000), error: None }
        }
        Some(2) => {
            let why = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
            HookOutcome { decision: Decision::Deny(clip(if why.is_empty() { "denied" } else { why }, 1000)), context: String::new(), error: None }
        }
        other => HookOutcome {
            decision: Decision::None,
            context: String::new(),
            error: Some(match other {
                Some(c) => format!("exited with {c}: {}", clip(stderr.trim(), 300)),
                None => "did not finish".into(),
            }),
        },
    }
}

/// Behind the comment that begins at `at`, when one does.
fn behind_comment(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    if rest.starts_with("<#") {
        return Some(at + rest[2..].find("#>").map_or(rest.len(), |i| i + 4));
    }
    rest.starts_with('#').then(|| at + rest.find('\n').unwrap_or(rest.len()))
}

/// Behind blanks, comments and empty statements of a PowerShell text.
fn behind_blanks(text: &str, mut at: usize) -> usize {
    loop {
        let rest = &text[at..];
        let next = behind_comment(text, at).unwrap_or(text.len() - rest.trim_start_matches(|c: char| c.is_whitespace() || c == ';').len());
        if next == at {
            return at;
        }
        at = next;
    }
}

/// Behind the bracket that opens at `at`; `None` when it is never closed.
fn behind_bracket(text: &str, at: usize) -> Option<usize> {
    behind(text, at, false)
}

/// The same, or for a `statement` that begins at `at` where that ends: at a `;` or a
/// line break outside of comments, quotes and `@{…}`. Cut at one in a comment, the
/// second half of it would run as a command nobody has judged.
fn behind(text: &str, at: usize, statement: bool) -> Option<usize> {
    let (mut depth, mut quote, mut i) = (0usize, None, at);
    while let Some(c) = text[i..].chars().next() {
        // (`C:\a#b` is a name.)
        let begins = quote.is_none() && (depth > 0 || text[..i].ends_with(|p: char| p.is_whitespace() || matches!(p, '\'' | '"' | '}' | ',')));
        if let Some(next) = begins.then(|| behind_comment(text, i)).flatten() {
            i = next;
            continue;
        }
        i += c.len_utf8();
        match (quote, c) {
            (Some('"') | None, '`') => i += if text[i..].starts_with("\r\n") { 2 } else { text[i..].chars().next().map_or(0, char::len_utf8) },
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, ';' | '\n') if statement && depth == 0 => return Some(i - 1),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && !statement {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    (statement && depth == 0 && quote.is_none()).then_some(i)
}

/// Where the app's own lines may stand in the text of a hook: behind `using …`
/// and `param(…)`, which PowerShell takes as the first ones only. `None`:
/// nowhere, for `process { … }` and the like want to be alone.
pub(crate) fn first_place(text: &str) -> Option<usize> {
    let word = |at: usize, w: &str| text.get(at..at + w.len()).is_some_and(|t| t.eq_ignore_ascii_case(w)) && !text[at + w.len()..].starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '\\'));
    let (mut place, mut at) = (0, behind_blanks(text, 0));
    while word(at, "using") {
        place = behind(text, at, true)?;
        at = behind_blanks(text, place);
    }
    // `[CmdletBinding()]param(…)`: what stands in front belongs to it.
    let mut param = at;
    while text[param..].starts_with('[') {
        param = behind_blanks(text, behind_bracket(text, param)?);
    }
    if word(param, "param") {
        place = behind_bracket(text, behind_blanks(text, param + "param".len()))?;
        at = behind_blanks(text, place);
    }
    let alone = |w: &&str| word(at, *w) && text[behind_blanks(text, at + w.len())..].starts_with('{');
    (!["begin", "process", "end", "dynamicparam"].iter().any(alone)).then_some(place)
}

/// Whether a hook takes its input as `$input`.
fn takes_input(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("${input}") || low.match_indices("$input").any(|(i, w)| !low[i + w.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// JSON in letters that are the same in every code page.
fn in_ascii(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            out.extend(c.encode_utf16(&mut [0; 2]).iter().map(|u| format!("\\u{u:04x}")));
        }
    }
    out
}

/// Gives `$input` the letters back that [`in_ascii`] took: a hook may look into
/// the text itself (`"$input" -like '*báo cáo*'`). All other escapes stay, the
/// `C:\\u00e1` of a path too. (`$input` in plain words here would have PowerShell
/// read the input of a hook that names it in a comment only, and reads by itself.
/// An enumerator again, for `$input.MoveNext()`.)
const LETTERS: &str = r"Set-Variable input @(Get-Variable input -ValueOnly | % { [regex]::Unescape(($_ -replace '\\\\|\\(?!u(?!00[0-7])[0-9a-f]{4})', '$0$0')) }).GetEnumerator()";

/// PowerShell says 1 for every program that failed, and the 2 of a guard would
/// block nothing. Less than `exec_sessions::POWERSHELL_END`: only the end of the
/// hook counts, for `git diff --quiet` in front of an answer has not failed. (A
/// program that worked and wrote to stderr under `2>&1` has not either.) Nor is
/// the 2 of `$hits = rg …; if ($hits) { exit 2 }` an answer: `$?` stays as it was
/// when that `if`, the last statement (`[-3]`, two are the app's own), was not
/// entered, and the hook answers there by itself.
const END: &str = r"$__q=$?; Set-StrictMode -Off; if(-not $__q){$__s=@($MyInvocation.MyCommand.ScriptBlock.Ast.EndBlock.Statements | ? {$_.Extent.Text -ne '$__q=$?'})[-3]; if($LASTEXITCODE -and ($__s -is [Management.Automation.Language.PipelineAst] -or $__s.Extent.Text -notmatch '\bexit\s+2|decision')){exit $LASTEXITCODE}; if(-not ($null -ne $LASTEXITCODE -and $Error.Count -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*')){exit 1}}";

/// What PowerShell gets for a hook: its text, with the app's own lines around it.
fn around(run: &str) -> String {
    let Some((head, rest)) = first_place(run).map(|at| run.split_at(at)) else { return run.to_string() };
    let letters = if takes_input(run) { LETTERS } else { "" };
    // One that looks at the code by itself says how it ends: behind `rg …; if
    // ($LASTEXITCODE -eq 0) { … }` the 2 of a missing file is no answer.
    let low = run.to_ascii_lowercase();
    let end = if low.contains("lastexitcode") || low.contains("$?") { "" } else { END };
    format!("{head}\n{}\n{letters}\n{rest}\n{end}", crate::exec_sessions::POWERSHELL_START)
}

/// Runs one hook with `input` on stdin.
pub async fn run_hook(hook: &Hook, event: &str, tool: &str, cwd: &str, input: &Value) -> HookOutcome {
    let secs = hook.timeout_secs.unwrap_or(30).clamp(1, 600);
    // A hidden PowerShell reads and writes in the PC's old code page, in which
    // a hook that looks for "báo cáo" never finds it: as for every command.
    let text = around(&hook.run);
    let mut given = input.to_string();
    // (`$input` is read by PowerShell itself, at times before that line has run.)
    if first_place(&hook.run).is_none() || takes_input(&hook.run) {
        given = in_ascii(&given);
    }
    let mut cmd = tokio::process::Command::new("powershell.exe");
    if std::env::var_os("PYTHONIOENCODING").is_none() {
        cmd.env("PYTHONIOENCODING", "utf-8");
    }
    crate::proc::hide(&mut cmd)
        .args(["-NoProfile", "-NonInteractive", "-Command", &text])
        .current_dir(cwd)
        .env("PUNI_HOOK_EVENT", event)
        .env("PUNI_HOOK_TOOL", tool)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match crate::proc::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => return HookOutcome { decision: Decision::None, context: String::new(), error: Some(format!("could not start: {e}")) },
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(given.as_bytes()).await;
    }
    match tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output()).await {
        Ok(Ok(out)) => interpret(out.status.code(), &String::from_utf8_lossy(&out.stdout), &String::from_utf8_lossy(&out.stderr)),
        Ok(Err(e)) => HookOutcome { decision: Decision::None, context: String::new(), error: Some(e.to_string()) },
        Err(_) => HookOutcome { decision: Decision::None, context: String::new(), error: Some(format!("timed out after {secs} s")) },
    }
}

/// Before a tool call: the first deny wins. Returns `Err(reason)` to block.
pub async fn before_tool(cfg: &HooksConfig, tool: &str, args: &Value, cwd: &str, session: &str) -> Result<(), String> {
    if disabled() {
        return Ok(());
    }
    let input = json!({ "event": "pre_tool", "tool": tool, "args": args, "cwd": cwd, "session": session, "app": "PUNI" });
    for hook in cfg.pre_tool.iter().filter(|h| matches(h, tool)) {
        if let Decision::Deny(reason) = run_hook(hook, "pre_tool", tool, cwd, &input).await.decision {
            return Err(format!("Error: blocked by hook `{}`: {reason}", hook.run));
        }
    }
    Ok(())
}

/// After a tool call: notes to append to its result.
pub async fn after_tool(cfg: &HooksConfig, tool: &str, args: &Value, result: &str, ok: bool, cwd: &str, session: &str) -> String {
    if disabled() {
        return String::new();
    }
    let clipped: String = result.chars().take(32_000).collect();
    let input = json!({ "event": "post_tool", "tool": tool, "args": args, "result": clipped, "ok": ok, "cwd": cwd, "session": session, "app": "PUNI" });
    let mut notes = Vec::new();
    for hook in cfg.post_tool.iter().filter(|h| matches(h, tool)) {
        let out = run_hook(hook, "post_tool", tool, cwd, &input).await;
        match (&out.decision, out.error) {
            (Decision::Deny(reason), _) => notes.push(format!("[hook `{}` flagged this result]\n{reason}", hook.run)),
            (_, Some(e)) => notes.push(format!("[hook `{}` failed: {e}]", hook.run)),
            _ if !out.context.trim().is_empty() => notes.push(format!("[hook `{}`]\n{}", hook.run, out.context.trim())),
            _ => {}
        }
    }
    notes.join("\n\n")
}

/// At the end of a turn (in the background; output is not used).
pub fn on_stop(cfg: &HooksConfig, cwd: &str, session: &str, outcome: &str, final_text: &str) {
    if disabled() || cfg.stop.is_empty() {
        return;
    }
    let hooks = cfg.stop.clone();
    let text: String = final_text.chars().take(16_000).collect();
    let input = json!({ "event": "stop", "cwd": cwd, "session": session, "outcome": outcome, "final_text": text, "app": "PUNI" });
    let cwd = cwd.to_string();
    tokio::spawn(async move {
        for h in &hooks {
            let _ = run_hook(h, "stop", "", &cwd, &input).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_and_answers() {
        let h = |m: &str| Hook { matcher: m.into(), run: "x".into(), timeout_secs: None };
        assert!(matches(&h(""), "exec") && matches(&h("exec|write_file"), "write_file") && !matches(&h("exec"), "exec_session"));
        assert!(matches(&h("mcp_*"), "mcp_github_search") && matches(&h("*_file"), "edit_file") && !matches(&h("mcp_*"), "git"));
        assert_eq!(interpret(Some(0), r#"{"decision":"deny","reason":"no rm"}"#, "").decision, Decision::Deny("no rm".into()));
        assert_eq!(interpret(Some(0), "looks fine", "").context, "looks fine");
        assert_eq!(interpret(Some(2), "", "not allowed").decision, Decision::Deny("not allowed".into()));
        let failed = interpret(Some(1), "", "boom");
        assert_eq!(failed.decision, Decision::None);
        assert!(failed.error.unwrap().contains("boom"));
        let cfg: HooksConfig = serde_json::from_value(json!({ "preTool": [{ "match": "exec", "run": "a", "timeoutSecs": 5 }] })).unwrap();
        assert_eq!(cfg.pre_tool[0].timeout_secs, Some(5));
    }

    #[tokio::test]
    async fn a_pre_tool_hook_can_block() {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let cfg = HooksConfig {
            pre_tool: vec![Hook { matcher: "exec".into(), run: "$i = [Console]::In.ReadToEnd() | ConvertFrom-Json; if ($i.args.command -like '*rm*') { [Console]::Error.Write('no deletes'); exit 2 }".into(), timeout_secs: Some(60) }],
            ..Default::default()
        };
        let blocked = before_tool(&cfg, "exec", &json!({ "command": "rm -rf x" }), &cwd, "s").await;
        assert!(blocked.unwrap_err().contains("no deletes"));
        assert!(before_tool(&cfg, "exec", &json!({ "command": "ls" }), &cwd, "s").await.is_ok());
        assert!(before_tool(&cfg, "read_file", &json!({ "path": "rm.txt" }), &cwd, "s").await.is_ok());
    }

    #[test]
    fn finds_the_first_place_that_is_free_in_a_hook() {
        let at = |text: &'static str| first_place(text).map(|i| &text[i..]);
        for text in ["", "python guard.py", "$i = [Console]::In.ReadToEnd()", "[Console]::Error.Write('x'); exit 2", "[string]$x = 'a'", "param-x", "using-x", "# param(\n'x'", "process x", "Get-Process"] {
            assert_eq!(at(text), Some(text), "{text}");
        }
        for (text, rest) in [
            ("using namespace System.Text\n'x'", "\n'x'"),
            ("# a note\nUsing namespace System.Text; using module a\n'x'", "\n'x'"),
            ("using namespace System.Text", ""),
            ("param($x = 'báo)') 'x'", " 'x'"),
            ("<# param( #> [CmdletBinding()]\nParam (\n  [string]$x = \"a`\")\", # it's )\n  $y = (1 + 2)\n)\n'x'", "\n'x'"),
            ("using namespace System.IO\nparam()'x'", "'x'"),
            ("param(<# tên) #> $x = 1) 'x'", " 'x'"),
            // A `;` that ends nothing, and one that does.
            ("using namespace System.IO # cho [Path]; del cu.txt\n'x'", "\n'x'"),
            ("using namespace System.IO # one; two\nusing namespace System.Text # three; four", ""),
            ("using namespace <# a; b #> System.IO <# c;\nd #>; 'x'", "; 'x'"),
            ("using namespace System.IO;# a; b\n'x'", ";# a; b\n'x'"),
            ("using module 'C:\\a;b\\it''s.psm1'; 'x'", "; 'x'"),
            ("using module \"C:\\a`\";b\"# c; d\n'x'", "\n'x'"),
            ("using module C:\\a#b.psm1; 'x'", "; 'x'"),
            ("using module @{\n  ModuleName = 'a' # ; }\n  ModuleVersion = '1'; Guid = 'b'\n}\n'x'", "\n'x'"),
            ("using module `\r\n  a; 'x'", "; 'x'"),
            ("using namespace System.IO\r\n'x'", "\n'x'"),
        ] {
            assert_eq!(at(text), Some(rest), "{text}");
        }
        for text in ["process { $_ }", "param($x) begin { 1 } end { 2 }", "end\n{ 1 }", "param($x", "[a", "using module 'a; x", "using module @{ a = 1; 'x'"] {
            assert_eq!(at(text), None, "{text}");
        }
        assert!(takes_input("$Input | ConvertFrom-Json") && takes_input("${input}") && takes_input("@($input)") && !takes_input("$inputText = 1; $x.input"));
        assert_eq!(in_ascii("{\"a\":\"báo 😀\"}"), "{\"a\":\"b\\u00e1o \\ud83d\\ude00\"}");
        assert_eq!(serde_json::from_str::<Value>(&in_ascii(&json!("Đường 😀\n").to_string())).unwrap(), json!("Đường 😀\n"));
    }

    /// The path as PowerShell gets it, and the reason as the model does.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_hook_reads_and_writes_vietnamese() {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let args = json!({ "path": "báo cáo.xlsx" });
        let read = "$i = [Console]::In.ReadToEnd() | ConvertFrom-Json;";
        let look = "if ($i.args.path -like '*báo cáo*') { [Console]::Error.Write('không được'); exit 2 }";
        let no = "{ [Console]::Error.Write('không được'); exit 2 }";
        for run in [
            format!("{read} {look}"),
            format!("$i = $input | ConvertFrom-Json; {look}"),
            format!("param($no = 'ừ')\n{read} {look}"),
            format!("using namespace System.Text\n{read} {look}"),
            // Those that look into the text itself.
            format!("if (\"$input\" -like '*báo cáo*') {no}"),
            format!("$t = $input | Out-String; if ($t -match 'báo cáo') {no}"),
            format!("param($no = 'ừ')\nforeach ($line in $input) {{ if ($line -like '*báo cáo*') {no} }}"),
            format!("[void]$input.MoveNext(); if ($input.Current -match 'báo cáo') {no}"),
            format!("if ([Console]::In.ReadToEnd() -match 'báo cáo') {no}"),
            // (One that only speaks of it reads by itself.)
            format!("# not $input, which is empty\n{read} {look}"),
        ] {
            let cfg = HooksConfig { pre_tool: vec![Hook { matcher: "write_file".into(), run: run.clone(), timeout_secs: Some(60) }], ..Default::default() };
            let said = before_tool(&cfg, "write_file", &args, &cwd, "s").await.unwrap_err();
            assert!(said.ends_with("không được"), "{run}: {said}");
            assert!(before_tool(&cfg, "write_file", &json!({ "path": "bao cao.xlsx" }), &cwd, "s").await.is_ok(), "{run}");
        }
        // One that wants to be alone hears it as well.
        let alone = Hook { matcher: String::new(), run: format!("end {{ {read} if ($i.args.path -like '*báo cáo*') {{ exit 2 }} }}"), timeout_secs: Some(60) };
        assert!(matches!(run_hook(&alone, "pre_tool", "write_file", &cwd, &json!({ "args": args })).await.decision, Decision::Deny(_)));
        // And what was no letter stays as JSON has it.
        let odd = json!({ "path": "C:\\u00e1\\\\á", "text": "\u{1b}[0m \"x\" $0 \\d\n\u{7f}\u{a0}😀" });
        for run in ["[Console]::Out.Write(\"[$input]\")", "$i = $input | ConvertFrom-Json; '[' + ($i | ConvertTo-Json -Compress) + ']'"] {
            let said = run_hook(&Hook { matcher: String::new(), run: run.into(), timeout_secs: Some(60) }, "pre_tool", "exec", &cwd, &odd).await;
            assert_eq!(serde_json::from_str::<Value>(&said.context).ok(), Some(json!([odd])), "{run}: {said:?}");
        }
    }

    /// `python guard.py` is what most hooks are.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_hook_ends_with_the_code_of_its_program() {
        let dir = std::env::temp_dir().join(format!("puni-hook {}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("guard.cmd"), "@echo off\r\necho no batch 1>&2\r\nexit /b 2\r\n").unwrap();
        let guard = format!("& '{}'", dir.join("guard.cmd").to_string_lossy());
        let cwd = dir.to_string_lossy().to_string();
        let deny = |why: &str| (Decision::Deny(why.to_string()), None);
        let (fine, failed) = ((Decision::None, None), |code: i32| (Decision::None, Some(code)));
        let cases = [
            (guard.clone(), deny("no batch")),
            (format!("$input | {guard} | Out-Null # done"), deny("no batch")),
            (format!("$i = $input | ConvertFrom-Json; if ($i.tool) {{ {guard} }}"), deny("no batch")),
            (format!("param($x = 1)\nGet-Item C:\\nope -ErrorAction SilentlyContinue; {guard}"), deny("no batch")),
            ("cmd /c exit 2".into(), deny("denied")),
            ("exit 2".into(), deny("denied")),
            ("cmd /c exit 7".into(), failed(7)),
            ("cmd /c exit 1".into(), failed(1)),
            ("exit 5".into(), failed(5)),
            // An error of PowerShell itself is no answer.
            ("Get-Item C:\\nope".into(), failed(1)),
            ("cmd /c exit 0; Get-Item C:\\nope".into(), failed(1)),
            ("throw 'x'".into(), failed(1)),
            ("$x = (".into(), failed(1)),
            // What ends well has not failed, whatever was asked on the way.
            (String::new(), fine.clone()),
            ("Set-StrictMode -Version Latest; Write-Output hi".into(), fine.clone()),
            ("cmd /c 'echo warn 1>&2 & exit 0' 2>&1".into(), fine.clone()),
            ("cmd /c exit 2; Write-Output copied".into(), fine.clone()),
            ("cmd /c exit 1; if ($LASTEXITCODE) { '{\"decision\":\"deny\",\"reason\":\"commit first\"}' }".into(), deny("commit first")),
            ("cmd /c exit 2; if ($LASTEXITCODE -eq 0) { exit 2 }".into(), failed(1)),
            (format!("{guard}; exit $LASTEXITCODE"), deny("no batch")),
            // A program that is only looked at: the hook answers by itself.
            (format!("$hits = {guard}; if ($hits) {{ exit 2 }}"), failed(1)),
            (format!("$hits = {guard}\nif ($hits) {{\n  '{{\"decision\":\"deny\",\"reason\":\"x\"}}'\n}}"), failed(1)),
            (format!("$hits = {guard}; foreach ($h in $hits) {{ exit 2 }}"), failed(1)),
            (format!("if ($true) {{ {guard} }}"), deny("no batch")),
            (format!("if ($false) {{ exit 2 }}; {guard}"), deny("no batch")),
            // (What stands in a comment runs nowhere.)
            ("using namespace System.IO # cho [Path]; exit 5\n[Console]::Error.Write([Path]::GetFileName('a/no.txt')); exit 2".into(), deny("no.txt")),
            // Blocks stay alone.
            ("process { Write-Output hi }".into(), fine.clone()),
            ("begin { $a = 1 } end { cmd /c exit 0 }".into(), fine.clone()),
            ("end { [Console]::Error.Write('no block'); exit 2 }".into(), deny("no block")),
        ];
        let input = json!({ "tool": "exec" });
        for part in cases.chunks(6) {
            let hooks: Vec<Hook> = part.iter().map(|(run, _)| Hook { matcher: String::new(), run: run.clone(), timeout_secs: Some(60) }).collect();
            let got = futures_util::future::join_all(hooks.iter().map(|h| run_hook(h, "pre_tool", "exec", &cwd, &input))).await;
            for ((run, (decision, code)), out) in part.iter().zip(&got) {
                let said = out.error.as_ref().map(|e| e.split(':').next().unwrap_or("").to_string());
                assert_eq!((&out.decision, said), (decision, code.map(|c| format!("exited with {c}"))), "{run}: {out:?}");
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
