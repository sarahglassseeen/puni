//! Tool output on its way to the model: terminal codes and progress bars are
//! taken out, repeated lines folded, and text over the limit is kept in a file
//! while the model gets its beginning and end and where to find the rest.

use std::fs;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex::Regex;

/// Days a saved output is kept.
const KEEP: Duration = Duration::from_secs(5 * 24 * 3600);

/// Where long outputs are saved (readable in every workspace scope).
pub fn dir() -> PathBuf {
    crate::config::data_dir().join("cache").join("tool-output")
}

/// Deletes outputs nobody will ask for any more (at start), and scripts of
/// commands that a crash left behind.
pub fn sweep() {
    for e in [dir(), std::env::temp_dir().join("puni-exec")].iter().filter_map(|d| fs::read_dir(d).ok()).flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|d| d > KEEP));
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Saves a full output; returns its path.
pub fn save(text: &str) -> Option<PathBuf> {
    let d = dir();
    fs::create_dir_all(&d).ok()?;
    let name = format!("{}-{}.txt", chrono::Local::now().format("%m%d-%H%M%S"), &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let path = d.join(name);
    fs::write(&path, text).ok()?;
    Some(path)
}

// ---------------------------------------------------------------- cleaning

/// Text as a terminal would show it: escape sequences gone, a line that was
/// rewritten with CR (progress bars) in its last state.
pub fn plain_terminal(text: &str) -> String {
    if !text.contains(['\u{1b}', '\r', '\u{8}', '\u{9b}', '\0', '\u{7}']) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut line = String::new();
    // CR seen: the next text overwrites the line.
    let mut rewind = false;
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\u{1b}' => match it.next() {
                Some('[') => {
                    while let Some(&n) = it.peek() {
                        it.next();
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | '^' | '_') => {
                    // Until BEL or ESC \.
                    while let Some(n) = it.next() {
                        if n == '\u{7}' || (n == '\u{1b}' && it.peek() == Some(&'\\') && it.next().is_some()) {
                            break;
                        }
                    }
                }
                Some('(' | ')' | '#') => {
                    it.next();
                }
                _ => {}
            },
            '\u{9b}' => {
                while let Some(&n) = it.peek() {
                    it.next();
                    if ('\u{40}'..='\u{7e}').contains(&n) {
                        break;
                    }
                }
            }
            '\n' => {
                out.push_str(&line);
                out.push('\n');
                line.clear();
                rewind = false;
            }
            '\r' => rewind = true,
            '\u{8}' => {
                line.pop();
            }
            c if c.is_control() && c != '\t' => {}
            c => {
                if rewind {
                    line.clear();
                    rewind = false;
                }
                line.push(c);
            }
        }
    }
    out.push_str(&line);
    out
}

/// A line of a progress display: what it says besides how far it is, and the
/// percentage. A percentage alone is none (a price list, a coverage table): it
/// takes a drawn bar, or the time that is left.
fn progress(line: &str) -> Option<(String, f32)> {
    // `[====>   ]`, `10% []`, `#####  12.3%`, `45%|####5   |`, `50K .......... ..........  3%`
    static BAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[ .*~-]*[=#>][ =#>.*~-]*\]|%\s*\[\s*\]|\[\s{3,}\]|^[#=O\s-]*#[#=O\s-]*[\d.]+%$|\d%\|[\s\d]*#[#\s\d]*\||(?:\.{5,}\s+){2,}\d+%").expect("pattern"));
    static LEFT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\beta[:\s]*(?:\d+:\d|\d+\s*[smh]\b|-)").expect("pattern"));
    static COUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d:\d\d|\(\d+/\d+\)").expect("pattern"));
    // All that moves: bars, percentages, amounts, rates, counters, times.
    static MOVES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[█▓░▏▎▍▌▋▊▉━╸╺⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏#=>]+|\.{5,}|\d+(?:\.\d+)?\s*/\s*\d+(?:\.\d+)?|\d+(?::\d\d)+|\d+(?:[.,]\d+)*\s*(?:%|(?:[kKMGT]i?B?|B|bytes)(?:/s)?\b|it/s|[smh]\b)|\d{1,3}(?:,\d{3})+").expect("pattern"));
    static PERCENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)\s*%").expect("pattern"));
    let t = line.trim();
    if t.len() > 300 {
        return None;
    }
    let (percent, rate) = (t.contains('%'), t.contains("B/s") || t.contains("it/s"));
    let drawn = t.contains(['█', '▓', '░', '━', '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏']);
    if !(drawn || percent && BAR.is_match(t) || (percent || rate) && LEFT.is_match(t) || percent && rate && COUNT.is_match(t)) {
        return None;
    }
    let words = MOVES.replace_all(t, "").chars().filter(|c| !c.is_whitespace() && !matches!(c, '[' | ']' | '|' | '.' | '-')).collect();
    Some((words, PERCENT.captures(t).and_then(|c| c[1].parse().ok()).unwrap_or(0.0)))
}

/// Steps of builds and package managers that say nothing when they go well:
/// the word, one name, a version and something in parentheses, and nothing
/// behind it (`Checking page7.html ... BROKEN LINK`).
fn routine_step(line: &str) -> Option<&'static str> {
    const STEPS: &[&str] = &[
        "Compiling ", "Downloading ", "Downloaded ", "Checking ", "Fresh ", "Unpacking ", "Installing ", "Adding ", "Locking ", "Updating ", "Collecting ", "Requirement already satisfied: ", "Using cached ", "Documenting ",
        "Preparing to unpack ", "Setting up ", "Selecting previously unselected package ", "go: downloading ", "Restored ",
    ];
    static REST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\S+(?:\s+v?\d\S*)?(?:\s+(?:over\s+)?\([^()]*(?:\([^()]*\)[^()]*)*\))*\s*(?:\.{1,3}|…)?$").expect("pattern"));
    let t = line.trim();
    // Lines that are nothing but an address say whether it worked.
    let fetched = [("Get:", "Get:"), ("Hit:", "Hit:"), ("npm http fetch GET 200 ", "npm http fetch"), ("npm http fetch GET 304 ", "npm http fetch")];
    if let Some((_, name)) = fetched.iter().find(|(s, _)| t.starts_with(s)) {
        return Some(name);
    }
    STEPS.iter().find(|s| t.strip_prefix(**s).is_some_and(|r| REST.is_match(r) || s.starts_with("Requirement") && r.contains(" in ") && r.ends_with(')'))).copied()
}

/// Folds runs of lines that only take room: equal ones, progress displays and
/// long lists of routine build steps. What was left out is said.
pub fn fold(text: &str) -> String {
    const SAME: usize = 4;
    const PROGRESS: usize = 4;
    const STEPS: usize = 12;
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches(['\r', ' '])).collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        // Equal lines (blank ones down to a single one).
        let same = lines[i..].iter().take_while(|x| **x == l).count();
        if l.is_empty() && same > 2 {
            out.push(String::new());
            i += same;
            continue;
        }
        if !l.is_empty() && same >= SAME {
            out.push(l.to_string());
            out.push(format!("[the line above {} more times]", same - 1));
            i += same;
            continue;
        }
        if let Some((words, mut so_far)) = progress(l) {
            // The same words, and it goes on: `Q1 ███ 12%`, `Q2 █ 4%` is a chart.
            let n = lines[i..].iter().take_while(|x| progress(x).is_some_and(|(w, p)| w == words && std::mem::replace(&mut so_far, p) <= p)).count();
            if n >= PROGRESS {
                out.push(format!("[{} earlier progress lines]", n - 1));
                out.push(lines[i + n - 1].to_string());
                i += n;
                continue;
            }
        }
        if let Some(step) = routine_step(l) {
            let n = lines[i..].iter().take_while(|x| routine_step(x).is_some()).count();
            if n >= STEPS {
                out.push(lines[i].to_string());
                out.push(format!("[{} more lines like \"{}…\"]", n - 2, step.trim_end()));
                out.push(lines[i + n - 1].to_string());
                i += n;
                continue;
            }
        }
        out.push(l.to_string());
        i += 1;
    }
    out.join("\n")
}

/// What a program wrote to stderr under `2>&1`, without the error record
/// Windows PowerShell 5.1 makes of its first line: a build that went well
/// would read like a failure.
fn without_records(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i].trim();
        i += 1;
        if !(l.starts_with("+ FullyQualifiedErrorId : NativeCommandError")) {
            out.push(lines[i - 1].to_string());
            continue;
        }
        // Back to "At line:2 char:1", then to "program : text" before it.
        let recent = out.len().saturating_sub(12);
        let at = out[recent..].iter().rposition(|x| (x.starts_with("At ")) && x.contains("char:")).map(|n| recent + n);
        let said = at.and_then(|a| (a.saturating_sub(6)..a).rev().find_map(|n| Some((n, out[n].split_once(" : ").filter(|(p, _)| !p.is_empty() && !p.contains(' '))?.1.to_string()))));
        let (Some(at), Some((n, first))) = (at, said) else {
            out.push(lines[i - 1].to_string());
            continue;
        };
        out.truncate(at);
        out[n] = first;
        // (A blank line follows the record.)
        i += usize::from(lines.get(i).is_some_and(|x| x.trim().is_empty()));
    }
    out.join("\n")
}

/// `Write-Error` names the whole script it stands in, in front of its message,
/// and that is all of what was put around the command. It goes. (The console
/// breaks it anywhere, so the blanks do not count.)
fn without_script(text: &str) -> Option<String> {
    static AROUND: LazyLock<Regex> = LazyLock::new(|| {
        use crate::exec_sessions::{POWERSHELL_END as END, POWERSHELL_START as START};
        let loose = |t: &str| t.chars().filter(|c| !c.is_whitespace()).map(|c| regex::escape(&c.to_string())).collect::<Vec<_>>().join(r"\s*");
        Regex::new(&format!(r"(?s){}.*?{}\s*:\s", loose(&START[..40]), loose(&END[END.len() - 40..]))).expect("regex")
    });
    let found = text.contains("$OutputEncoding") && AROUND.is_match(text);
    found.then(|| AROUND.replace_all(text, "").into_owned())
}

/// Terminal output ready for the model.
pub fn tidy(text: &str) -> String {
    let plain = plain_terminal(text);
    let plain = without_script(&plain).unwrap_or(plain);
    fold(&if plain.contains("NativeCommandError") { without_records(&plain) } else { plain })
}

// ------------------------------------------------------------------ limits

/// Cuts `text` to about `max` characters at line breaks. `head` is the share
/// (0..1) of the room the beginning gets. `None` when it fits.
fn cut(text: &str, max: usize, head: f32) -> Option<(String, String, usize, usize)> {
    let total = text.chars().count();
    if total <= max {
        return None;
    }
    let head_room = (max as f32 * head) as usize;
    let tail_room = max - head_room;
    let at = |n: usize| text.char_indices().nth(n).map(|(i, _)| i).unwrap_or(text.len());
    let mut a = at(head_room);
    let mut b = at(total - tail_room);
    // Whole lines, unless that would throw away most of a part.
    if let Some(n) = text[..a].rfind('\n').filter(|n| *n * 2 > a) {
        a = n + 1;
    }
    if let Some(n) = text[b..].find('\n').filter(|n| *n * 2 < text.len() - b) {
        b += n + 1;
    }
    let gone = &text[a..b];
    Some((text[..a].to_string(), text[b..].to_string(), gone.chars().count(), gone.matches('\n').count()))
}

/// `text` within `max` characters; the full text is saved when something had
/// to go, and the model is told where.
pub fn fit(text: &str, max: usize, head: f32) -> String {
    fitted(text, max, head, 0)
}

/// [`fit`] for the output of a command that failed: more of its end, and the
/// first lines with errors from the part that is left out.
pub fn fit_failed(text: &str, max: usize) -> String {
    fitted(text, max, 0.3, 8)
}

/// The lines of `gone` that tell of errors, with their numbers in the text.
fn errors_in(gone: &str, before: usize, most: usize) -> String {
    let tells = |l: &str| {
        let low = l.to_lowercase();
        !low.contains("0 error") && !low.contains("no error") && ["error:", "error[", "error ts", " error ", "fatal:", "failed", "panicked at", "exception:", "cannot find"].iter().any(|m| low.contains(m)) || l.starts_with("E  ") || low.starts_with("error")
    };
    let mut seen: Vec<&str> = Vec::new();
    let mut out = String::new();
    for (i, l) in gone.lines().enumerate() {
        if seen.len() < most && tells(l) && !seen.contains(&l.trim()) {
            seen.push(l.trim());
            out.push_str(&format!("\n{}: {}", before + i + 1, l.trim().chars().take(200).collect::<String>()));
        }
    }
    out
}

fn fitted(text: &str, max: usize, head: f32, errors: usize) -> String {
    let max = max.max(1_000);
    let Some((start, end, chars, lines)) = cut(text, max.saturating_sub(260), head) else { return text.to_string() };
    let told = if errors > 0 { errors_in(&text[start.len()..text.len() - end.len()], start.matches('\n').count(), errors) } else { String::new() };
    let told = if told.is_empty() { told } else { format!(" Lines in it that tell of errors:{told}\n") };
    let lines = if lines > 0 { format!("{lines} lines, ") } else { String::new() };
    let rest = match save(text) {
        Some(p) => format!("All of it is in {} (read_file with offset/limit, or grep that file)", crate::workspaces::clean_win_path(&p)),
        None => "Ask for less (a filter, a range)".into(),
    };
    format!("{}\n[… {lines}{chars} characters left out here. {rest}{told} …]\n{}", start.trim_end_matches('\n'), end)
}

/// Several results of one round together stay within `total`: the longest
/// ones are cut further.
pub fn balance(results: &mut [String], total: usize) {
    let mut sizes: Vec<usize> = results.iter().map(|r| r.chars().count()).collect();
    if sizes.iter().sum::<usize>() <= total || results.len() < 2 {
        return;
    }
    // The size above which results are cut, so that the sum fits.
    let mut sorted = sizes.clone();
    sorted.sort_unstable();
    let mut left = total;
    let mut cap = total;
    for (i, s) in sorted.iter().enumerate() {
        let share = left / (sorted.len() - i);
        if *s > share {
            cap = share.max(2_000);
            break;
        }
        left -= s;
    }
    for (r, s) in results.iter_mut().zip(sizes.iter_mut()) {
        if *s > cap {
            *r = fit(r, cap, 0.6);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Write-Error` names the script it stands in: all that was put around the
    /// command, broken at the width of the console.
    #[test]
    fn an_error_of_a_script_is_only_its_message() {
        use crate::exec_sessions::{POWERSHELL_END, POWERSHELL_START};
        let script = format!("{POWERSHELL_START}; $__f=[Text.Encoding]\nif (-not (Test-Path $f)) {{ Write-Error \"no $f\"; exit 2 }}\n{POWERSHELL_END}");
        let wrapped: String = script.split('\n').flat_map(|l| l.chars().collect::<Vec<_>>().chunks(119).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>()).collect::<Vec<_>>().join("\r\n");
        let said = format!("before\r\n{wrapped} : no config.json\r\n    + CategoryInfo          : NotSpecified: (:) [Write-Error], WriteErrorException\r\n");
        assert_eq!(tidy(&said).trim_end(), "before\nno config.json\n    + CategoryInfo          : NotSpecified: (:) [Write-Error], WriteErrorException");
        let other = "$OutputEncoding = [Console]::OutputEncoding\nis how one sets it";
        assert_eq!(tidy(other), other);
    }

    #[test]
    fn terminal_codes_and_progress_bars_go() {
        let raw = "\u{1b}[1;32mok\u{1b}[0m done\r\n10%\r 50%\r100%\nab\u{8}c\u{1b}]0;title\u{7}!\n";
        assert_eq!(plain_terminal(raw), "ok done\n100%\nac!\n");
        assert_eq!(plain_terminal("chào\tbạn\n"), "chào\tbạn\n");
    }

    #[test]
    fn repeated_lines_are_folded() {
        let mut t = String::from("start\n");
        t.push_str(&"same\n".repeat(6));
        for i in 0..10 {
            t.push_str(&format!("Downloading {}% [{}]\n", i * 10, "=".repeat(i)));
        }
        for i in 0..30 {
            t.push_str(&format!("   Compiling crate-{i} v1.0.{i}\n"));
        }
        t.push_str("error: boom\n\n\n\n\nend");
        let f = fold(&t);
        assert_eq!(
            f,
            "start\nsame\n[the line above 5 more times]\n[9 earlier progress lines]\nDownloading 90% [=========]\n   Compiling crate-0 v1.0.0\n[28 more lines like \"Compiling…\"]\n   Compiling crate-29 v1.0.29\nerror: boom\n\nend"
        );
        // Data stays: numbers alone are no progress display.
        let data: String = (1..40).map(|i| format!("{i} {}\n", i * 7)).collect();
        assert_eq!(fold(&data), data);
    }

    /// A percentage makes no progress display, and a word at the front no
    /// routine: what each line says would be gone.
    #[test]
    fn data_with_percentages_and_lines_that_say_more_stay() {
        let many = |n: usize, line: &dyn Fn(usize) -> String| (1..=n).map(|i| line(i) + "\n").collect::<String>();
        for text in [
            many(8, &|i| format!("SP0{i},{}%", 7 + i % 4)),
            many(6, &|i| format!("Tháng {i}: tăng {}%", 13 - i)),
            many(9, &|i| format!("src/mod_{i}.py      {}     {i}    {}%", 70 + i, 90 - i)),
            many(8, &|i| format!("s.css:{i}:.c{i} {{ width: {i}0% }}")),
            many(11, &|i| format!("{}F{} [ {i}%]", ".".repeat(i), ".".repeat(12 - i))),
            many(8, &|i| format!("- [ ] việc {i} ({i}0%)")),
            many(6, &|i| format!("[*] {i}0% of users like feature {i}")),
            many(6, &|i| format!("Q{} {} {}%", i % 4 + 1, "█".repeat(7 - i), 90 - 10 * i)),
            many(6, &|i| format!("disk{i} {}0% used, 5{i} MB/s", 9 - i)),
            many(14, &|i| format!("Checking page{i}.html ... {}", if i == 7 { "BROKEN LINK" } else { "ok" })),
            many(14, &|i| format!("Installing step {i}: {}", if i == 7 { "failed, see log" } else { "done" })),
            many(14, &|i| format!("Updating price of item {i} to {i}.5")),
            many(14, &|i| format!("npm http fetch GET {} https://r.npmjs.org/a{i}", if i == 7 { 404 } else { 500 })),
        ] {
            assert_eq!(fold(&text), text);
        }
    }

    #[test]
    fn displays_of_progress_and_routine_steps_are_folded() {
        for line in [
            &(|i| format!("Downloading {i}0% [{}]", "=".repeat(i))) as &dyn Fn(usize) -> String,
            &|i| format!(" {i}0%|{}{}| {i}/9 [00:0{i}<00:0{}, 1.{i}it/s]", "█".repeat(i), " ".repeat(9 - i), 9 - i),
            &|i| format!(" {i}0%|{}{}| {i}/9 [00:0{i}<00:0{}]", "#".repeat(i), " ".repeat(9 - i), 9 - i),
            &|i| format!("{} {i}{i}.{i}%", "#".repeat(i * 3)),
            &|i| format!("   {} {i}.{i}/9.9 MB 2.{i} MB/s eta 0:00:0{}", "━".repeat(i * 4), 9 - i),
            &|i| format!("model.bin: {i}{i}% of 1.2GiB at 3.{i}MiB/s ETA 00:0{}", 9 - i),
            &|i| format!("{i}00K .......... .......... .......... .......... ..........  {i}% 1.{i}M"),
            &|i| format!("Receiving objects:  {i}0% ({i}0/99), {i}.10 MiB | 2.{i}0 MiB/s"),
            &|i| format!("[{}{}] {i}0%", "#".repeat(i), ".".repeat(9 - i)),
        ] {
            let text = (1..=8).map(|i| line(i) + "\n").collect::<String>();
            assert_eq!(fold(&text), format!("[7 earlier progress lines]\n{}\n", line(8).trim_end()));
        }
        for line in [
            &(|i| format!("   Compiling crate-{i} v1.0.{i} (C:\\work\\crate{i})")) as &dyn Fn(usize) -> String,
            &|i| format!("Collecting package{i}>=1.{i} (from -r requirements.txt (line {i}))"),
            &|i| format!("Unpacking lib{i}:amd64 (1.{i}-2ubuntu1) over (1.0-1) ..."),
            &|i| format!("Requirement already satisfied: p{i}>=2 in c:\\python312\\lib\\site-packages (from x) (2.{i})"),
            &|i| format!("Get:{i} http://archive.ubuntu.com/ubuntu jammy/main amd64 lib{i} amd64 1.{i} [12 kB]"),
            &|i| format!("npm http fetch GET 200 https://registry.npmjs.org/a{i} {i}ms (cache hit)"),
            &|i| format!("    Checking serde{i} v1.{i}"),
        ] {
            let text = (1..=14).map(|i| line(i) + "\n").collect::<String>();
            let f = fold(&text);
            assert!(f.lines().count() == 3 && f.contains("[12 more lines like"), "{f}");
        }
    }

    #[test]
    fn stderr_is_no_error_record() {
        let record = |first: &str| format!("cargo : {first}\nAt line:2 char:1\n+ cargo build 2>&1\n+ ~~~~~~~~~~~~~~~~~\n    + CategoryInfo          : NotSpecified: ({first}:String) [], RemoteException\n    + FullyQualifiedErrorId : NativeCommandError\n \n");
        assert_eq!(tidy(&format!("{}Finished", record("   Compiling a"))), "   Compiling a\nFinished");
        // A real error of a cmdlet stays.
        let real = "Get-Item : Cannot find path 'C:\\x'\nAt line:1 char:1\n+ Get-Item C:\\x\n+ ~~~~\n    + CategoryInfo          : ObjectNotFound\n    + FullyQualifiedErrorId : PathNotFound,Microsoft.PowerShell.Commands.GetItemCommand";
        assert_eq!(tidy(&format!("{real}\n{}x", record("warn"))), format!("{real}\nwarn\nx"));
        assert_eq!(tidy("grep NativeCommandError\n    + FullyQualifiedErrorId : NativeCommandError"), "grep NativeCommandError\n    + FullyQualifiedErrorId : NativeCommandError");
    }

    #[test]
    fn errors_in_the_part_left_out_are_told() {
        let mut lines: Vec<String> = (0..3_000).map(|i| format!("ok {i}")).collect();
        lines[1_500] = "error[E0308]: mismatched types".into();
        lines[1_600] = "error[E0308]: mismatched types".into();
        let f = fit_failed(&lines.join("\n"), 4_000);
        assert_eq!(f.matches("1501: error[E0308]: mismatched types").count(), 1, "{f}");
        assert!(!f.contains("1601:") && f.contains("All of it is in ") && f.ends_with("ok 2999"));
        if let Some(p) = f.split("All of it is in ").nth(1).and_then(|r| r.split(".txt").next()) {
            let _ = fs::remove_file(format!("{p}.txt"));
        }
    }

    #[test]
    fn long_text_keeps_both_ends_and_the_rest_is_saved() {
        std::env::set_var("PUNIBOT_TEST_OUTPUT", "1");
        let text: String = (0..5_000).map(|i| format!("line {i}\n")).collect();
        let f = fit(&text, 4_000, 0.5);
        assert!(f.chars().count() <= 4_100, "{}", f.chars().count());
        assert!(f.starts_with("line 0\nline 1\n") && f.trim_end().ends_with("line 4999"));
        let note = f.lines().find(|l| l.starts_with("[…")).unwrap();
        assert!(note.contains("characters left out here"), "{note}");
        if let Some(p) = note.split("All of it is in ").nth(1).and_then(|r| r.split(".txt").next()) {
            let p = format!("{p}.txt");
            assert_eq!(fs::read_to_string(&p).unwrap(), text);
            let _ = fs::remove_file(p);
        }
        assert_eq!(fit("short", 4_000, 0.5), "short");
    }

    #[test]
    fn a_round_shares_its_room() {
        let mut r = vec!["a".repeat(500), "b\n".repeat(20_000), "c\n".repeat(3_000)];
        balance(&mut r, 20_000);
        assert_eq!(r[0].len(), 500);
        assert!(r[1].chars().count() < 14_500 && r[2] == "c\n".repeat(3_000), "{}", r[1].chars().count());
        for l in r[1].lines().filter(|l| l.contains("All of it is in ")) {
            if let Some(p) = l.split("All of it is in ").nth(1).and_then(|x| x.split(".txt").next()) {
                let _ = fs::remove_file(format!("{p}.txt"));
            }
        }
    }
}
