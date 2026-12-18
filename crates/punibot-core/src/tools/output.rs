//! Tool output on its way to the model: terminal codes and progress bars are
//! taken out, repeated lines folded, and text over the limit is kept in a file
//! while the model gets its beginning and end and where to find the rest.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// Days a saved output is kept.
const KEEP: Duration = Duration::from_secs(5 * 24 * 3600);

/// Where long outputs are saved (readable in every workspace scope).
pub fn dir() -> PathBuf {
    crate::config::data_dir().join("cache").join("tool-output")
}

/// Deletes outputs nobody will ask for any more (at start).
pub fn sweep() {
    for e in fs::read_dir(dir()).into_iter().flatten().flatten() {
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

/// A line of a progress display: the same words with other numbers.
fn progress_shape(line: &str) -> Option<String> {
    let t = line.trim();
    let moving = t.contains('%') || t.contains("B/s") || t.contains("ETA") || t.contains("eta ") || t.contains(['█', '▓', '░', '━', '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏']) || t.contains("===>") || t.contains("####");
    if !moving || t.len() > 300 {
        return None;
    }
    Some(t.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).filter(|c| !matches!(c, '█' | '▓' | '░' | '━' | '#' | '=' | '>' | ' ' | '.' | '-')).collect::<String>().replace("00", "0").replace("00", "0"))
}

/// Steps of builds and package managers that say nothing when they go well.
fn routine_step(line: &str) -> Option<&'static str> {
    const STEPS: &[&str] = &[
        "Compiling ", "Downloading ", "Downloaded ", "Checking ", "Fresh ", "Unpacking ", "Installing ", "Adding ", "Locking ", "Updating ", "Collecting ", "Requirement already satisfied", "Using cached ", "Documenting ",
        "Preparing to unpack ", "Setting up ", "Selecting previously unselected ", "Get:", "Hit:", "Pulling fs layer", "npm http fetch ", "go: downloading ", "Restored ",
    ];
    let t = line.trim_start();
    STEPS.iter().find(|s| t.strip_prefix(**s).is_some_and(|r| !r.trim().is_empty())).copied()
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
        if let Some(shape) = progress_shape(l) {
            let n = lines[i..].iter().take_while(|x| progress_shape(x).is_some_and(|s| s == shape)).count();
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

/// Terminal output ready for the model.
pub fn tidy(text: &str) -> String {
    fold(&plain_terminal(text))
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
    let max = max.max(1_000);
    let Some((start, end, chars, lines)) = cut(text, max.saturating_sub(260), head) else { return text.to_string() };
    let lines = if lines > 0 { format!("{lines} lines, ") } else { String::new() };
    let rest = match save(text) {
        Some(p) => format!("All of it is in {} (read_file with offset/limit, or grep that file)", crate::workspaces::clean_win_path(&p)),
        None => "Ask for less (a filter, a range)".into(),
    };
    format!("{}\n[… {lines}{chars} characters left out here. {rest} …]\n{}", start.trim_end_matches('\n'), end)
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
