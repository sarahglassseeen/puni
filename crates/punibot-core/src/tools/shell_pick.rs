//! Which shell a command is for. Models write Bash far more surely than
//! Windows PowerShell 5.1, and often without saying so: a heredoc, `| head`,
//! `export` or `rm -rf` goes to Git Bash when it is installed, PowerShell's own
//! syntax to PowerShell (7 when there is one). For 5.1, which knows no `&&` and
//! `||`, chains are rewritten.

use crate::coding::command_risk::Dialect;
use crate::exec_sessions::ShellKind;
use crate::tools::shell_env::{shells, Shells};

#[derive(Debug, Clone, PartialEq)]
pub struct Picked {
    pub kind: ShellKind,
    /// The command as that shell should get it.
    pub command: String,
    /// Said with the result when the model did not ask for this shell.
    pub note: Option<&'static str>,
}

impl Picked {
    pub fn dialect(&self) -> Dialect {
        dialect(&self.kind)
    }
}

pub fn dialect(kind: &ShellKind) -> Dialect {
    match kind {
        ShellKind::Bash(_) => Dialect::Posix,
        ShellKind::Cmd => Dialect::Cmd,
        _ => Dialect::PowerShell,
    }
}

/// Signs of PowerShell: cmdlets, its variables and operators, its escapes.
fn powershell_signs(cmd: &str) -> bool {
    let low = cmd.to_lowercase();
    const MARKS: &[&str] = &["$env:", "$_", "$psscriptroot", "$null", "$true", "$false", "[console]", "[system.", "[io.", "[math]", "[datetime]", "@'", "@\"", "@{", "-erroraction", "-literalpath", "`n", "`t", "`\"", " -eq ", " -ne ", " -like ", " -match ", " -gt ", " -lt ", " -and ", "param("];
    if MARKS.iter().any(|m| low.contains(m)) {
        return true;
    }
    // Verb-Noun
    const VERBS: &[&str] = &[
        "get", "set", "new", "remove", "select", "where", "foreach", "write", "out", "test", "invoke", "start", "stop", "copy", "move", "rename", "import", "export", "convertto", "convertfrom", "format", "sort", "measure", "add", "clear", "join",
        "split", "resolve", "expand", "compress", "compare", "group", "tee", "wait", "restart", "register", "unregister", "enable", "disable", "install", "uninstall", "find", "update", "read",
    ];
    let words = low.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).filter(|w| w.contains('-'));
    for w in words {
        if let Some((v, n)) = w.split_once('-') {
            if VERBS.contains(&v) && n.len() > 2 && n.chars().all(|c| c.is_ascii_alphanumeric()) && cmd.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).any(|o| o.eq_ignore_ascii_case(w) && (o.starts_with(|c: char| c.is_ascii_uppercase()) || n.starts_with("object") || n.starts_with("item") || n.starts_with("content"))) {
                return true;
            }
        }
    }
    // $name = value
    let t = cmd.trim_start();
    t.starts_with('$') && t[1..].split('=').next().is_some_and(|n| n.trim_end().chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && t.contains('='))
}

/// A path with backslashes outside quotes: Bash would eat them.
fn bare_windows_path(cmd: &str) -> bool {
    let (mut sq, mut dq) = (false, false);
    let c: Vec<char> = cmd.chars().collect();
    for i in 0..c.len() {
        match c[i] {
            '\'' if !dq => sq = !sq,
            '"' if !sq => dq = !dq,
            '\\' if !sq => {
                let (before, after) = (i.checked_sub(1).map(|j| c[j]), c.get(i + 1));
                let part = |x: char| x.is_alphanumeric() || matches!(x, '_' | '.' | ':' | '-' | ')');
                if before.is_some_and(part) && after.is_some_and(|a| part(*a) && !matches!(a, ')' | '.' | ';')) && !(dq && matches!(after, Some('n' | 't'))) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Signs of a POSIX shell that PowerShell does not understand.
fn posix_signs(cmd: &str) -> bool {
    let low = cmd.to_lowercase();
    let t = low.trim_start();
    const MARKS: &[&str] = &[
        "<<'", "<<\"", "<<eof", "<<-", "<< '", "<< eof", "/dev/null", "| head", "|head", "| tail", "|tail", "| grep", "|grep", "| sed", "| awk", "| xargs", "|xargs", "| wc", "|wc", "| cut ", "| tr ", "| sort -", "| uniq", "| tee ", " -rf ", " -fr ",
        "; then", "; do", "; fi", "; done", "[[ ", "$((", "&>/", "2>&1 | tail", "\\\n", " -exec ", " -maxdepth ", "#!/bin", "| python -", "| bash", "| sh", "$(cat ", "| jq ",
    ];
    if MARKS.iter().any(|m| low.contains(m)) {
        return true;
    }
    const FIRST: &[&str] = &["export ", "source ", "chmod ", "touch ", "ln -s", "ls -", "rm -", "cp -", "mkdir -p ", "mv -", "which ", "grep ", "sed ", "awk ", "head ", "tail ", "find . ", "find ./", "wc ", "for ", "if [", "while ", "test ", "du -", "df -", "uname", "cat <<", "sudo ", "env ", "unzip ", "tar ", "diff -"];
    let starts = |s: &str| FIRST.iter().any(|f| s.starts_with(f)) && !(s.starts_with("for ") && !s.contains("; do") && !s.contains("\ndo")) && !(s.starts_with("while ") && s.contains("while ("));
    if starts(t) || low.split(['\n', ';', '|', '&']).any(|s| starts(s.trim_start())) {
        return true;
    }
    // NAME=value command
    cmd.trim_start().split_once('=').is_some_and(|(n, rest)| !n.is_empty() && n.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit()) && rest.split_once(' ').is_some_and(|(_, c)| !c.trim().is_empty()))
}

/// cmd.exe's own syntax.
fn cmd_signs(cmd: &str) -> bool {
    let low = cmd.to_lowercase();
    let t = low.trim_start();
    (t.starts_with("dir /") || t.starts_with("del /") || t.starts_with("rd /") || t.starts_with("rmdir /") || t.starts_with("copy /") || t.starts_with("type nul") || t.starts_with("set ") && t.contains('=') || t.contains("if exist ") || t.contains("if not exist ") || t.contains("%userprofile%") || t.contains("%appdata%") || t.contains("%cd%") || t.contains("%~dp0") || t.starts_with("mklink "))
        && !powershell_signs(cmd)
}

/// A chain is at the top level of the command, or somewhere inside.
fn has_chain(cmd: &str) -> bool {
    let mut quote = None;
    let c: Vec<char> = cmd.chars().collect();
    for i in 0..c.len() {
        match (quote, c[i]) {
            (Some(q), x) if x == q => quote = None,
            (None, q @ ('"' | '\'')) => quote = Some(q),
            (None, x @ ('&' | '|')) if c.get(i + 1) == Some(&x) => return true,
            _ => {}
        }
    }
    false
}

/// `nul` is a file for Bash, one that Windows can hardly delete again.
fn bash_nul(cmd: &str) -> String {
    let re = regex::Regex::new(r"(?i)((?:\d|&)?>{1,2}\s*)nul(\s|$|[|&;)\n])").expect("pattern");
    re.replace_all(cmd, "$1/dev/null$2").into_owned()
}

pub fn pick(command: &str, asked: Option<&str>) -> Result<Picked, String> {
    pick_from(command, asked, &shells())
}

pub fn pick_from(command: &str, asked: Option<&str>, have: &Shells) -> Result<Picked, String> {
    let power = |note| match &have.pwsh {
        Some(p) => Picked { kind: ShellKind::Pwsh(p.clone()), command: command.to_string(), note },
        None => Picked { kind: ShellKind::PowerShell, command: chains_for_ps51(command), note },
    };
    let bash = |note| have.bash.as_ref().map(|b| Picked { kind: ShellKind::Bash(b.clone()), command: bash_nul(command), note });
    let asked = asked.map(|a| a.trim().to_ascii_lowercase()).filter(|a| !a.is_empty() && a != "auto" && a != "default");
    if let Some(a) = asked {
        let a = a.rsplit(['/', '\\']).next().unwrap_or(&a).trim_end_matches(".exe").to_string();
        return match a.as_str() {
            "cmd" => Ok(Picked { kind: ShellKind::Cmd, command: command.to_string(), note: None }),
            "bash" | "sh" | "zsh" | "git_bash" | "git-bash" | "gitbash" => bash(None).ok_or_else(|| "Git Bash is not installed on this PC; write the command for PowerShell".to_string()),
            "powershell" | "pwsh" | "ps" => Ok(power(None)),
            other => Err(format!("unsupported shell '{other}'; use 'powershell', 'bash' (Git Bash) or 'cmd', or leave it out")),
        };
    }
    if powershell_signs(command) {
        return Ok(power(None));
    }
    if cmd_signs(command) {
        return Ok(Picked { kind: ShellKind::Cmd, command: command.to_string(), note: Some("ran in cmd.exe") });
    }
    if !bare_windows_path(command) && (posix_signs(command) || has_chain(command)) {
        if let Some(p) = bash(Some("ran in Git Bash")) {
            return Ok(p);
        }
    }
    Ok(power(None))
}

// ---------------------------------------------------- && and || for 5.1

/// Rewrites `a && b || c` with what Windows PowerShell 5.1 has. `__ok` tells
/// whether the command before worked: by its exit code when it was a program
/// (5.1 takes any output on stderr for an error), else by `$?`.
pub fn chains_for_ps51(cmd: &str) -> String {
    if !has_chain(cmd) {
        return cmd.to_string();
    }
    let chars: Vec<char> = cmd.chars().collect();
    let mut at = 0;
    match rewrite(&chars, &mut at, None) {
        Some(body) => format!("function __ok($q){{if($null -ne $global:LASTEXITCODE){{$global:LASTEXITCODE -eq 0}}else{{$q}}}}\n{body}"),
        None => cmd.to_string(),
    }
}

/// The statements up to `close`, rewritten. `None` when the quoting is broken.
fn rewrite(c: &[char], at: &mut usize, close: Option<char>) -> Option<String> {
    let mut out = String::new();
    let mut parts: Vec<(char, String)> = Vec::new();
    let mut cur = String::new();
    let mut op = ' ';
    fn emit(parts: &mut Vec<(char, String)>, op: &mut char, cur: &mut String, out: &mut String, more: bool) {
        parts.push((*op, std::mem::take(cur)));
        *op = ' ';
        if parts.len() == 1 {
            out.push_str(&parts[0].1);
        } else {
            for (i, (o, text)) in parts.iter().enumerate() {
                let run = format!("$global:LASTEXITCODE=$null; {}; $__t=__ok $?", text.trim());
                match (i, o) {
                    (0, _) => out.push_str(&run),
                    (_, '&') => out.push_str(&format!("; if($__t){{ {run} }}")),
                    _ => out.push_str(&format!("; if(-not $__t){{ {run} }}")),
                }
            }
            if more {
                out.push_str("; $__t=$null");
            }
        }
        parts.clear();
    }
    while *at < c.len() {
        let x = c[*at];
        if Some(x) == close {
            *at += 1;
            emit(&mut parts, &mut op, &mut cur, &mut out, false);
            return Some(out);
        }
        let next = c.get(*at + 1).copied();
        match x {
            '\'' => {
                cur.push(x);
                *at += 1;
                loop {
                    let q = *c.get(*at)?;
                    cur.push(q);
                    *at += 1;
                    if q == '\'' {
                        break;
                    }
                }
            }
            '"' => {
                cur.push(x);
                *at += 1;
                loop {
                    let q = *c.get(*at)?;
                    cur.push(q);
                    *at += 1;
                    if q == '`' {
                        cur.push(*c.get(*at)?);
                        *at += 1;
                    } else if q == '"' {
                        break;
                    }
                }
            }
            '@' if matches!(next, Some('\'' | '"')) => {
                let q = next?;
                loop {
                    let ch = *c.get(*at)?;
                    cur.push(ch);
                    *at += 1;
                    if ch == '\n' && c.get(*at) == Some(&q) && c.get(*at + 1) == Some(&'@') {
                        cur.push(q);
                        cur.push('@');
                        *at += 2;
                        break;
                    }
                }
            }
            '`' => {
                cur.push(x);
                *at += 1;
                if let Some(n) = c.get(*at) {
                    cur.push(*n);
                    *at += 1;
                }
            }
            '#' if cur.is_empty() || cur.ends_with(char::is_whitespace) => {
                // Comments go: the line break after them may become a ';'.
                while c.get(*at).is_some_and(|n| *n != '\n') {
                    *at += 1;
                }
            }
            '(' | '{' => {
                cur.push(x);
                *at += 1;
                let end = if x == '(' { ')' } else { '}' };
                cur.push_str(&rewrite(c, at, Some(end))?);
                cur.push(end);
            }
            '&' | '|' if next == Some(x) => {
                parts.push((op, std::mem::take(&mut cur)));
                op = x;
                *at += 2;
                // A chain may go on in the next line.
                while c.get(*at).is_some_and(|n| n.is_whitespace()) {
                    *at += 1;
                }
            }
            ';' | '\n' => {
                *at += 1;
                emit(&mut parts, &mut op, &mut cur, &mut out, true);
                out.push(x);
            }
            _ => {
                cur.push(x);
                *at += 1;
            }
        }
    }
    if close.is_some() {
        return None;
    }
    emit(&mut parts, &mut op, &mut cur, &mut out, false);
    Some(out)
}

// ------------------------------------------------------------------ servers

/// A command that stays up until it is stopped.
pub fn is_server(cmd: &str) -> bool {
    let l = cmd.to_lowercase();
    const MARKS: &[&str] = &[
        "npm start", "npm run dev", "npm run start", "npm run serve", "npm run preview", "npm run watch", "yarn dev", "yarn start", "yarn serve", "pnpm dev", "pnpm start", "pnpm run dev", "bun dev", "bun run dev", "vite", "next dev", "next start", "nuxt dev", "astro dev",
        "ng serve", "gatsby develop", "webpack serve", "webpack-dev-server", "--watch", " -w ", "nodemon", "live-server", "http-server", "json-server", "serve -", "npx serve", "http.server", "flask run", "uvicorn ", "gunicorn ", "hypercorn ", "runserver", "streamlit run",
        "gradio ", "jupyter ", "mkdocs serve", "hugo server", "jekyll serve", "rails s", "php -s", "artisan serve", "cargo watch", "trunk serve", "dotnet watch", "air ", "docker compose up", "docker-compose up", "redis-server", "mongod", "ollama serve", "tail -f",
        "-wait", "logcat", "ping -t", "ngrok ", "cloudflared tunnel", "adb logcat", "storybook",
    ];
    let detached = l.contains(" up -d") || l.contains("--detach") || l.contains("vite build") || l.contains("--watch=false") || l.contains("--no-watch") || l.contains("-wait:$false");
    !detached && MARKS.iter().any(|m| l.contains(m) || (m.ends_with(' ') && l.ends_with(m.trim_end())))
}

/// What servers print once they can be used.
pub fn says_ready(output: &str) -> bool {
    let l = output.to_lowercase();
    ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:", "listening on", "listening at", "server running", "ready in", "serving http on", "running on http", "started server", "compiled successfully", "watching for file changes", "application startup complete", "ready on"].iter().any(|m| l.contains(m))
}

/// Exit codes that are an answer, not a failure.
pub fn exit_meaning(cmd: &str, code: i32, dialect: Dialect) -> Option<&'static str> {
    let (segs, _) = crate::coding::command_risk::segments(cmd, dialect);
    // The last command decides; grep may sit before `| head`.
    let last = segs.iter().rev().find(|s| !s.inner)?;
    let name = |s: &crate::coding::command_risk::Segment| s.words.first().map(|w| w.text.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase().trim_end_matches(".exe").to_string()).unwrap_or_default();
    let head = name(last);
    let second = last.words.get(1).map(|w| w.text.to_lowercase()).unwrap_or_default();
    match (head.as_str(), code) {
        ("grep" | "rg" | "egrep" | "fgrep" | "findstr" | "select-string" | "ag" | "ack", 1) => Some("exit code 1 here means: nothing matched"),
        ("git", 1) if second == "grep" => Some("exit code 1 here means: nothing matched"),
        ("diff" | "fc" | "cmp", 1) => Some("exit code 1 here means: the files differ"),
        ("git", 1) if second == "diff" => Some("exit code 1 here means: there are differences"),
        ("test" | "[", 1) => Some("exit code 1 here means: the test is false"),
        ("where" | "which", 1) => Some("exit code 1 here means: not found"),
        ("robocopy", 0..=7) => Some("robocopy's codes 0 to 7 mean success"),
        ("find", 1) if dialect == Dialect::Posix => Some("find could not read some folders; the results above are valid"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn all() -> Shells {
        Shells { pwsh: None, bash: Some(PathBuf::from("bash.exe")) }
    }

    fn kind(c: &str) -> &'static str {
        match pick_from(c, None, &all()).unwrap().kind {
            ShellKind::Bash(_) => "bash",
            ShellKind::Cmd => "cmd",
            _ => "ps",
        }
    }

    #[test]
    fn the_syntax_decides() {
        for c in [
            "cat <<'EOF' > a.py\nprint(1)\nEOF", "ls -la | head -20", "export FOO=1; env", "rm -rf node_modules", "cargo build && cargo test", "npm test 2>&1 | tail -50", "for f in *.rs; do echo $f; done", "grep -rn TODO src | wc -l", "FOO=bar npm test",
            "which python", "touch a && echo ok", "find . -name '*.py' | xargs wc -l", "curl -s https://a.b/c | jq .x", "if [ -f a ]; then cat a; fi", "mkdir -p a/b && cd a/b && git init",
        ] {
            assert_eq!(kind(c), "bash", "{c}");
        }
        for c in [
            "Get-ChildItem -Recurse | Select-Object -First 5", "$env:PATH", "cargo test", "git status", "npm run build", "python C:\\Users\\PC\\a.py && echo ok", "Get-Content a.txt | Select-String foo", "$x = 5; $x + 1", "Test-Path a && Write-Output b",
            "if (Test-Path a) { 'x' }", "New-Item -ItemType Directory foo", "echo hi", "dotnet build", "while ($true) { break }", ".\\run.ps1 -Name x",
        ] {
            assert_eq!(kind(c), "ps", "{c}");
        }
        assert_eq!(kind("dir /b /s *.rs"), "cmd");
        assert_eq!(kind("if exist a.txt del a.txt"), "cmd");
        // Without Git Bash everything goes to PowerShell.
        let p = pick_from("a && b", None, &Shells::default()).unwrap();
        assert!(p.kind == ShellKind::PowerShell && p.command.contains("if($__t){ ") && p.note.is_none());
        assert!(pick_from("ls", Some("bash"), &Shells::default()).unwrap_err().contains("not installed"));
        assert!(pick_from("ls", Some("fish"), &all()).is_err());
        assert_eq!(pick_from("echo hi > nul 2>NUL; ls -l", Some("bash"), &all()).unwrap().command, "echo hi > /dev/null 2>/dev/null; ls -l");
    }

    #[test]
    fn chains_are_rewritten() {
        assert_eq!(chains_for_ps51("git status"), "git status");
        assert_eq!(chains_for_ps51("echo 'a && b'"), "echo 'a && b'");
        let t = chains_for_ps51("a x && b \"1 && 2\" || c; d");
        let body = t.split_once('\n').unwrap().1;
        assert_eq!(
            body,
            "$global:LASTEXITCODE=$null; a x; $__t=__ok $?; if($__t){ $global:LASTEXITCODE=$null; b \"1 && 2\"; $__t=__ok $? }; if(-not $__t){ $global:LASTEXITCODE=$null; c; $__t=__ok $? }; $__t=$null; d"
        );
        // Inside blocks, and with a comment at the end of the line.
        let t = chains_for_ps51("if ($x) { a && b } # why && how\nc");
        assert!(t.contains("if ($x) {$global:LASTEXITCODE=$null; a;") && t.ends_with("} \nc"), "{t}");
        // Broken quoting is left for PowerShell to complain about.
        assert_eq!(chains_for_ps51("a && 'b"), "a && 'b");
    }

    #[test]
    fn servers_and_exit_codes() {
        for c in ["npm run dev", "npx vite --port 3000", "python -m http.server 8000", "uvicorn app:app --reload", "docker compose up", "cargo watch -x test", "npx tsc --watch", "Get-Content a.log -Wait"] {
            assert!(is_server(c), "{c}");
        }
        for c in ["npm run build", "npx vite build", "docker compose up -d", "cargo test", "npm test", "python app.py"] {
            assert!(!is_server(c), "{c}");
        }
        assert!(says_ready("  ➜  Local:   http://localhost:5173/"));
        assert!(exit_meaning("git grep foo", 1, Dialect::PowerShell).is_some());
        assert!(exit_meaning("ls | grep foo", 1, Dialect::Posix).is_some());
        assert!(exit_meaning("robocopy a b /e", 3, Dialect::PowerShell).is_some());
        assert!(exit_meaning("grep foo a; cargo test", 1, Dialect::Posix).is_none());
        assert!(exit_meaning("grep foo a", 2, Dialect::Posix).is_none());
        assert!(exit_meaning("robocopy a b", 9, Dialect::PowerShell).is_none());
    }
}
