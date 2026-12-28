//! Is this turn getting anywhere? Judged by what the calls bring back, not by
//! how often they are made: the same test run after an edit is work, the same
//! call with the same result is not.
//!
//! A turn has `base` rounds. A round that brings something new (a file changed,
//! a result not seen before) costs none of them, up to `most` rounds in all;
//! a round that brings nothing eats one, and so does a failure, unless it is the
//! next one of somebody who mends: a command that fails otherwise than before,
//! after files were changed. So long work is not cut off in the middle, and a
//! turn that goes in circles ends early.

use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;

pub struct CallOutcome<'a> {
    pub name: &'a str,
    pub args: &'a Value,
    pub output: &'a str,
    pub is_error: bool,
    pub changed_files: bool,
    /// Asks how something that runs by itself is getting on.
    pub waits: bool,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Ok,
    /// For the model, behind the results.
    Nudge(String),
    /// No more tools: the model has to answer now, and why.
    Stop(String),
}

/// What a [`Verdict::Stop`] has found, without its order to answer now: for a
/// model that goes on because the user has said something new.
pub fn finding(stop: &str) -> &str {
    stop.split("Do not call tools any more").next().unwrap_or(stop).trim_end()
}

/// The same call with the same result: first word, plain word, the end.
const REPEATS: (u32, u32, u32) = (3, 5, 8);
/// The same for calls that wait for something.
const POLLS: (u32, u32, u32) = (10, 20, 30);
/// The same error of one tool, whatever the arguments.
const ERRORS: (u32, u32, u32) = (4, 7, 11);
/// Rounds in a row that brought nothing new.
const FLAT: (u32, u32, u32) = (5, 8, 12);
/// The same result although files were changed in between.
const EDITS_WITHOUT_EFFECT: u32 = 4;
/// A call made again after this many rounds is a fresh look, not a repeat.
const FORGET_AFTER: u32 = 6;
/// How far productive work may go past the configured rounds.
const STRETCH: u32 = 5;

/// Tools that only look: an answer already seen from them is no news, even when
/// the question was another one ("No matches found").
const LOOKING: &[&str] = &["read_file", "grep", "rg", "find_files", "list_dir", "code_search", "lsp", "git", "web_search", "web_fetch", "tool_search", "history_search", "search_sessions", "read_session"];

struct Call {
    result: u64,
    same: u32,
    /// Runs with this result after files had changed.
    after_edits: u32,
    round: u32,
    edits: u32,
    changes: u32,
}

pub struct Ledger {
    base: u32,
    most: u32,
    used: u32,
    /// Rounds that brought nothing new.
    eaten: u32,
    flat: u32,
    /// How often files were changed.
    edits: u32,
    /// The same with every call that may have changed some ([`may_change`]).
    changes: u32,
    /// `changes` when a command failed last.
    failed_at: u32,
    calls: HashMap<u64, Call>,
    results: HashSet<u64>,
    /// Every result since the user's message, also those that were cut away.
    ever: HashSet<u64>,
    /// Something really new came since the conversation was last shortened.
    fresh: bool,
    errors: HashMap<u64, u32>,
    warned_of_end: bool,
}

fn hash(parts: &[&str]) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// JSON text with sorted keys, so the order of the arguments does not matter.
fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            format!("{{{}}}", keys.iter().map(|k| format!("{k:?}:{}", canonical(&m[*k]))).collect::<Vec<_>>().join(","))
        }
        Value::Array(a) => format!("[{}]", a.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

/// What differs between two runs without meaning anything: clock times,
/// durations, long numbers and ids. Other numbers stay: "3 failed" and
/// "1 failed" are not the same result.
fn masked(text: &str) -> String {
    use std::sync::LazyLock;
    static VOLATILE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?x)
            \d{4}-\d\d-\d\d(?:[T\ ]\d\d:\d\d(?::\d\d)?(?:[.,]\d+)?(?:Z|[+-]\d\d:?\d\d)?)?
            | \b\d{1,2}:\d\d(?::\d\d)?(?:[.,]\d+)?\b
            | \b\d+(?:[.,]\d+)?\s?(?:ms|µs|ns|s|sec|secs|seconds?|min|mins|minutes?|giây|phút)\b
            | \b[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\b
            | \b(?:0x)?[0-9a-fA-F]*\d[0-9a-fA-F]{11,}\b
            | \b\d{9,}\b",
        )
        .unwrap()
    });
    let end = text.char_indices().nth(40_000).map(|(i, _)| i).unwrap_or(text.len());
    VOLATILE.replace_all(&text[..end], "#").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The line of a failed call that says why. A tool says it first; of a command
/// it is the last one (`Traceback …` or `Compiling …` stands before every error).
fn telling(text: &str) -> &str {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let end = lines.iter().rposition(|l| l.starts_with("Exit code: "));
    let own = end.and_then(|e| lines[..e].last()).filter(|l| **l != "(no output)");
    own.or(lines.first()).copied().unwrap_or("nothing")
}

/// An error without what was asked for: quoted parts, paths and numbers.
fn error_shape(text: &str) -> String {
    use std::sync::LazyLock;
    static GIVEN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#""[^"\n]*"|'[^'\n]*'|`[^`\n]*`|(?:[A-Za-z]:)?[^\s"'`]*[\\/][^\s"'`]*|\d+"#).unwrap());
    let line: String = telling(text).chars().take(300).collect();
    GIVEN.replace_all(&line, "#").to_string()
}

fn excerpt(text: &str) -> String {
    let line = telling(text);
    let mut out: String = line.chars().take(160).collect();
    if out.len() < line.len() {
        out.push('…');
    }
    out
}

fn shown(name: &str, args: &Value) -> String {
    let mut a: String = canonical(args).chars().take(140).collect();
    if a.chars().count() == 140 {
        a.push('…');
    }
    format!("{name}({a})")
}

/// A build, a type check or a test run that ended well.
fn passed_check(c: &CallOutcome) -> bool {
    !c.is_error && c.name == "exec" && c.args.get("command").and_then(Value::as_str).is_some_and(super::check_commands::is_check_command)
}

/// Whether a call may have changed files although nobody saw one change: a
/// command is watched only at the files the model has opened, a helper not at
/// all. So `sed -i` or a script behind a look with `cat` is an edit as well.
fn may_change(c: &CallOutcome) -> bool {
    if matches!(c.name, "coding_agent" | "spawn") {
        return !c.is_error;
    }
    let text = |k: &str| c.args.get(k).and_then(Value::as_str);
    let Some(command) = text("command").filter(|_| c.name == "exec") else { return false };
    let does_more = || !super::check_commands::is_check_command(command) && !super::approval::is_read_only_command(command, text("shell"));
    !c.is_error && does_more() || writes_source(command, text("shell"))
}

/// Whether a command line itself writes a file of the kind people work on. In
/// `sed -i … && cargo test` that has been done, however the test ends; where the
/// output of a test goes to a log, nothing was changed.
fn writes_source(command: &str, shell: Option<&str>) -> bool {
    use super::command_files::{effects, Effect, Role};
    let dialect = crate::tools::shell_pick::pick(command, shell).map_or(super::command_risk::Dialect::PowerShell, |p| p.dialect());
    // (Any folder will do: only the names count.)
    let here = Some(Path::new(r"C:\-"));
    let source = |e: &Effect| matches!(e.role, Role::Writes | Role::Moves | Role::Deletes) && super::code_search::is_source(&e.path);
    super::command_runs::runs(command, dialect, here).iter().any(|r| effects(r, here).iter().any(source))
}

/// Whether the same answer after every edit is as it should be: a check that
/// passes, a command that prints nothing, a look at what nobody has changed.
fn may_stay_the_same(c: &CallOutcome) -> bool {
    !c.is_error && (c.output.starts_with("(no output)") || (LOOKING.contains(&c.name) && c.name != "web_fetch") || passed_check(c))
}

/// How loud: 0 nothing, 1 first word, 2 plain word, 3 the end.
fn level(n: u32, at: (u32, u32, u32)) -> u8 {
    match n {
        n if n >= at.2 => 3,
        n if n == at.1 => 2,
        n if n == at.0 => 1,
        _ => 0,
    }
}

impl Ledger {
    /// `strict`: the rounds are a fixed allowance, also for productive work.
    pub fn new(base: u32, strict: bool) -> Self {
        let base = base.max(1);
        Ledger {
            base,
            most: if strict { base } else { base.saturating_mul(STRETCH) },
            used: 0,
            eaten: 0,
            flat: 0,
            edits: 0,
            changes: 0,
            failed_at: 0,
            calls: HashMap::new(),
            results: HashSet::new(),
            ever: HashSet::new(),
            fresh: false,
            errors: HashMap::new(),
            warned_of_end: false,
        }
    }

    /// The user said something, or a check sent the model back to work.
    pub fn new_input(&mut self) {
        *self = Ledger { most: self.most, edits: self.edits, changes: self.changes, failed_at: self.failed_at, ..Ledger::new(self.base, true) };
    }

    /// The older part of the conversation was shortened: what was read there is
    /// gone, so reading it again is work and no circle. But only when something
    /// new came since the last time: else a model that goes in circles in a
    /// small window fills it with the same files again and again, and every cut
    /// would let it begin anew. Failures and the rounds used up still count.
    pub fn forgot(&mut self) {
        if !std::mem::take(&mut self.fresh) {
            return;
        }
        self.results.clear();
        self.calls.clear();
        self.flat = 0;
    }

    /// Rounds made since the last input.
    pub fn used(&self) -> u32 {
        self.used
    }

    /// Rounds still allowed if nothing new comes.
    pub fn rounds_left(&self) -> u32 {
        (self.base.saturating_sub(self.eaten)).min(self.most.saturating_sub(self.used))
    }

    /// At least `n` rounds from here on: a failed check has to be repaired.
    pub fn grant(&mut self, n: u32) {
        self.eaten = self.eaten.min(self.base.saturating_sub(n));
        self.used = self.used.min(self.most.saturating_sub(n));
        self.warned_of_end = false;
    }

    /// One round of tool calls with their results.
    pub fn round(&mut self, calls: &[CallOutcome]) -> Verdict {
        self.used += 1;
        let (mut worst, mut text) = (0u8, String::new());
        let mut say = |l: u8, t: &dyn Fn() -> String| {
            if l > worst {
                (worst, text) = (l, t());
            }
        };
        let (mut progress, mut news, mut keeping_books, mut repeated) = (false, false, true, false);
        let mut this_round: HashSet<u64> = HashSet::new();
        let mut failed_at = self.failed_at;
        for c in calls {
            let args = canonical(c.args);
            let key = hash(&[c.name, &args]);
            if !this_round.insert(key) {
                continue;
            }
            keeping_books &= c.name == "todo_write";
            let result = hash(&[c.name, &masked(c.output)]);
            let new_result = self.results.insert(result);
            self.fresh |= self.ever.insert(result) || c.changed_files;
            let new_call = !self.calls.contains_key(&key);
            // Small steps with the same check behind each are work, too.
            let checked = self.calls.get(&key).is_some_and(|e| e.changes != self.changes) && passed_check(c);
            if c.changed_files {
                self.edits += 1;
            }
            if c.changed_files || may_change(c) {
                self.changes += 1;
            }
            // Without an edit in front of it, one more error may as well be a guess.
            let failed_command = c.is_error && matches!(c.name, "exec" | "exec_session");
            let mending = failed_command && new_result && self.changes > self.failed_at;
            if failed_command {
                failed_at = self.changes;
            }
            if c.changed_files || mending || checked || (!c.is_error && (new_result || (new_call && !LOOKING.contains(&c.name)))) {
                progress = true;
            }
            news |= new_result;

            // The same call, the same result.
            let (round, edits, changes) = (self.used, self.edits, self.changes);
            let e = self.calls.entry(key).or_insert(Call { result, same: 0, after_edits: 0, round, edits, changes });
            if e.result != result {
                (e.same, e.after_edits) = (0, 0);
            } else if edits != e.edits && !c.changed_files {
                e.after_edits = if may_stay_the_same(c) { 0 } else { e.after_edits + 1 };
                e.same = 0;
            } else if checked || round - e.round > FORGET_AFTER {
                e.same = 0;
            }
            e.same += 1;
            (e.result, e.round, e.edits, e.changes) = (result, round, edits, changes);
            let (same, after_edits) = (e.same, e.after_edits);
            repeated |= same > 1;
            let at = if c.waits { POLLS } else { REPEATS };
            say(level(same, at), &|| {
                let what = format!("You called {} {same} times and got the same result every time: {}", shown(c.name, c.args), excerpt(c.output));
                match (c.waits, level(same, at)) {
                    (_, 3) => format!("{what}\nDo not call tools any more. Tell the user what you tried, what came back, what stands in the way, and what you need from them or what they can do themselves."),
                    (true, _) => format!("{what}\nIt is not moving. Wait longer in one call, look at what it is waiting for (a question on its input?), stop it, or do other work meanwhile: when a background command ends, you are told."),
                    (false, 2) => format!("{what}\nAnother call like this will bring the same again. Take another way now: other arguments, another tool, or a smaller step that shows why it behaves like this. If you know enough, answer; if only the user can help, ask them."),
                    _ => format!("{what}\nIt will not change by repeating it. Read what the result says, change the arguments or the tool, or go on with what you already know."),
                }
            });
            if after_edits == EDITS_WITHOUT_EFFECT {
                say(1, &|| {
                    let what = format!("{} has given the same result after {after_edits} edits: {}", shown(c.name, c.args), excerpt(c.output));
                    if c.is_error {
                        format!("{what}\nYour edits may not reach what runs: another copy of the file, a build that was not made again, a cached result, another cause. Find that out first (print something from the changed place, check which file is loaded) before you edit further.")
                    } else {
                        format!("{what}\nIf this is what it should say, go on. If your edits were meant to change it, they may not reach what runs: another copy of the file, a build that was not made again, a cached result. Find that out before you edit further.")
                    }
                });
            }

            // The same error, whatever is tried.
            // A patch of which a part did not fit has written the rest.
            // The last line of a test run reads the same as long as one test fails:
            // what tells that somebody gets on is the rest of it.
            if c.is_error && !c.changed_files && !mending {
                let n = self.errors.entry(hash(&[c.name, &error_shape(c.output)])).or_insert(0);
                *n += 1;
                let n = *n;
                say(level(n, ERRORS), &|| {
                    let what = format!("{} has failed {n} times in the same way: {}", c.name, excerpt(c.output));
                    if n >= ERRORS.2 {
                        format!("{what}\nDo not call tools any more. Tell the user what you tried, the exact error, and what is needed to go on.")
                    } else {
                        format!("{what}\nStop guessing: find out first what is really there (list the folder, search by name, read the description of the tool), or take another tool.")
                    }
                });
            } else if new_result {
                // Something works: older failures count less.
                self.errors.retain(|_, n| {
                    *n = n.saturating_sub(2);
                    *n > 0
                });
            }
        }
        self.failed_at = failed_at;

        if progress {
            self.flat = 0;
        } else {
            self.eaten += 1;
            // Writing the plan down is neither news nor standing still; calls
            // made again have their own count.
            if !news && !keeping_books && !repeated {
                self.flat += 1;
                let flat = self.flat;
                say(level(flat, FLAT), &|| {
                    if flat >= FLAT.2 {
                        format!("The last {flat} rounds brought nothing you had not seen before. Do not call tools any more: answer with what you know, and say plainly what you could not find out.")
                    } else {
                        format!("The last {flat} rounds brought nothing you had not seen before. Say to yourself what exactly is still missing and where it could be; then look there, try something of another kind, or answer with what you know.")
                    }
                });
            } else if news {
                self.flat = 0;
            }
        }

        if worst == 3 {
            return Verdict::Stop(text);
        }
        let left = self.rounds_left();
        if left <= 2 && left > 0 && !self.warned_of_end && self.base > 3 {
            self.warned_of_end = true;
            let end = format!("Only {left} more round(s) of tools are left for this request. Finish the part that matters most, so that what is there works; then answer and say what is left to do.");
            return Verdict::Nudge(if text.is_empty() { end } else { format!("{text}\n\n{end}") });
        }
        if worst > 0 { Verdict::Nudge(text) } else { Verdict::Ok }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call<'a>(name: &'a str, args: &'a Value, output: &'a str) -> CallOutcome<'a> {
        CallOutcome { name, args, output, is_error: output.starts_with("Error"), changed_files: false, waits: name == "exec_session" }
    }

    fn one(l: &mut Ledger, name: &str, args: Value, output: &str) -> Verdict {
        l.round(&[call(name, &args, output)])
    }

    fn edit(l: &mut Ledger, n: usize) {
        l.round(&[CallOutcome { changed_files: true, ..call("edit_file", &json!({ "path": "a.rs", "n": n }), "Edited a.rs") }]);
    }

    /// A command that ends with an error.
    fn failing(l: &mut Ledger, command: &str, output: &str) -> Verdict {
        l.round(&[CallOutcome { is_error: true, ..call("exec", &json!({ "command": command }), output) }])
    }

    #[test]
    fn the_same_call_with_the_same_result_is_noticed_and_stopped() {
        let mut l = Ledger::new(40, false);
        let mut seen = Vec::new();
        for i in 1..=8 {
            // Another order of the arguments is the same call; times do not count.
            let args = if i % 2 == 0 { json!({"path": "a", "limit": 5}) } else { serde_json::from_str(r#"{"limit":5,"path":"a"}"#).unwrap() };
            match one(&mut l, "grep", args, &format!("no match, took {i}.2 s at 10:0{i}:11")) {
                Verdict::Ok => {}
                Verdict::Nudge(t) => {
                    assert!(t.contains("grep(") && t.contains("no match"), "{t}");
                    seen.push(i);
                }
                Verdict::Stop(t) => {
                    assert!(t.contains("Do not call tools"), "{t}");
                    assert!(finding(&t).contains("no match") && !finding(&t).contains("Do not call"), "{}", finding(&t));
                    seen.push(100 + i);
                }
            }
        }
        assert!(seen.contains(&3) && seen.contains(&5) && seen.last() == Some(&108), "{seen:?}");
    }

    #[test]
    fn another_result_is_progress() {
        let mut l = Ledger::new(5, false);
        for i in 0..20 {
            edit(&mut l, i);
            let out = format!("{} failed", 20 - i);
            assert_eq!(failing(&mut l, "cargo test", &out), Verdict::Ok, "round {i}");
            if l.used() >= 22 {
                break;
            }
        }
        assert!(l.rounds_left() > 0);
        // But never without an end.
        let mut l = Ledger::new(5, false);
        for i in 0..25 {
            one(&mut l, "exec", json!({"command": format!("step {i}")}), "done");
        }
        assert_eq!(l.rounds_left(), 0);
        let mut l = Ledger::new(5, true);
        for i in 0..5 {
            one(&mut l, "exec", json!({"command": format!("step {i}")}), "done");
        }
        assert_eq!(l.rounds_left(), 0);
    }

    /// Test after test is mended. The edits read alike (one line each), and so
    /// does the end of every run.
    #[test]
    fn mending_is_no_circle_although_every_run_still_fails() {
        let mut l = Ledger::new(40, false);
        for i in 0..60 {
            edit(&mut l, i);
            let out = format!("test result: FAILED. {i} passed; {} failed\n\nerror: test failed, to rerun pass `--lib`\nExit code: 101\nElapsed: 3.{i}s", 300 - i);
            assert_eq!(failing(&mut l, "cargo test", &out), Verdict::Ok, "run {i}");
        }
        assert!(l.rounds_left() > 2, "{}", l.rounds_left());
        // Several checks behind one edit belong to it, all of them.
        let mut l = Ledger::new(6, false);
        for i in 0..9 {
            edit(&mut l, i);
            let (args, build, test) = (json!({ "command": "npm run build" }), format!("error TS2322 in line {i}\nExit code: 2"), format!("{i} passed\nExit code: 1"));
            let test_args = json!({ "command": "npm test" });
            let v = l.round(&[CallOutcome { is_error: true, ..call("exec", &args, &build) }, CallOutcome { is_error: true, ..call("exec", &test_args, &test) }]);
            assert_eq!(v, Verdict::Ok, "{i}");
        }
        // One failing command after another without an edit is guessing.
        let mut l = Ledger::new(40, false);
        for i in 0..40 {
            failing(&mut l, &format!("try {i}"), &format!("no {} here\nExit code: 1", "x".repeat(i + 1)));
        }
        assert_eq!(l.rounds_left(), 0);
        // And edits after which it fails as before are a circle.
        let mut l = Ledger::new(40, false);
        let end = (1..20).find(|i| {
            edit(&mut l, *i);
            matches!(failing(&mut l, "cargo test", "3 failed\nerror: test failed\nExit code: 101"), Verdict::Stop(_))
        });
        assert_eq!(end, Some(12));
    }

    #[test]
    fn taking_turns_between_two_calls_is_a_loop_too() {
        let mut l = Ledger::new(40, false);
        let mut first = None;
        for i in 0..16 {
            let p = if i % 2 == 0 { "a" } else { "b" };
            match one(&mut l, "read_file", json!({ "path": p }), &format!("text of {p}")) {
                Verdict::Ok => {}
                Verdict::Nudge(_) => first = first.or(Some(i)),
                Verdict::Stop(_) => {
                    assert!(first == Some(4), "{first:?}");
                    return;
                }
            }
        }
        panic!("never stopped");
    }

    #[test]
    fn a_fresh_look_later_on_is_no_repeat() {
        let mut l = Ledger::new(40, false);
        for i in 0..30 {
            let v = if i % 8 == 0 { one(&mut l, "git", json!({"action": "status"}), "clean") } else { one(&mut l, "exec", json!({"command": format!("c{i}")}), "ok") };
            assert_eq!(v, Verdict::Ok, "round {i}");
        }
    }

    #[test]
    fn edits_that_change_nothing_are_pointed_out() {
        let mut l = Ledger::new(40, false);
        let mut told = 0;
        for i in 0..7 {
            edit(&mut l, i);
            if let Verdict::Nudge(t) = failing(&mut l, "pytest", "E  assert 2 == 3\nExit code: 1") {
                assert!(t.contains("Your edits may not reach what runs"), "{t}");
                told += 1;
            }
        }
        assert_eq!(told, 1);
    }

    /// Who opens a file with `cat` and mends it with `sed`, or has a helper do
    /// it, mends it all the same: only nobody has seen the change.
    #[test]
    fn mending_with_commands_and_helpers_is_no_circle_either() {
        let test = |i: usize| format!("test result: FAILED. {i} passed; {} failed\n\nerror: test failed, to rerun pass `--lib`\nExit code: 101\nElapsed: 3.{i}s", 300 - i);
        let sed = |i: usize| json!({ "command": format!("sed -i 's/a{i}/b/' src/a.rs") });
        let edits: [&dyn Fn(&mut Ledger, usize) -> Verdict; 3] = [
            &|l, i| one(l, "exec", sed(i), "(no output)\nExit code: 0\nElapsed: 0.1s"),
            &|l, i| one(l, "exec", json!({ "command": format!("python fix.py {i}") }), "(no output)\nExit code: 0"),
            &|l, i| one(l, "coding_agent", json!({ "agent": "codex", "task": format!("mend test {i}") }), "[Codex finished in 30 s]\n\nDone."),
        ];
        for (n, mend) in edits.iter().enumerate() {
            let mut l = Ledger::new(40, false);
            for i in 0..60 {
                assert_eq!(mend(&mut l, i), Verdict::Ok, "way {n}, step {i}");
                assert_eq!(failing(&mut l, "cargo test", &test(i)), Verdict::Ok, "way {n}, run {i}");
            }
            assert!(l.rounds_left() > 2, "way {n}: {}", l.rounds_left());
        }
        // Both in one call, and a script that is written and run at once.
        let mut l = Ledger::new(40, false);
        for i in 0..60 {
            assert_eq!(failing(&mut l, &format!("sed -i 's/a{i}/b/' src/a.rs && cargo test"), &test(i)), Verdict::Ok, "{i}");
        }
        let mut l = Ledger::new(40, false);
        for i in 0..60 {
            assert_eq!(failing(&mut l, &format!("cat > a.py <<'EOF'\nprint({i})\nEOF\npython a.py"), &format!("{i} rows\nValueError: bad row\nExit code: 1")), Verdict::Ok, "{i}");
        }
        // Small steps with a check that passes behind each.
        let mut l = Ledger::new(40, false);
        for i in 0..45 {
            assert_eq!(one(&mut l, "exec", sed(i), "(no output)\nExit code: 0"), Verdict::Ok, "{i}");
            assert_eq!(one(&mut l, "exec", json!({"command": "cargo check --quiet"}), "(no output)\nExit code: 0"), Verdict::Ok, "{i}");
        }
        // A look, a check that passed and a log of the output are no edits.
        for (between, run) in [("cat src/a.rs", "cargo test"), ("cargo check", "cargo test"), ("git status", "cargo test 2>&1 | tee run.log")] {
            let mut l = Ledger::new(40, false);
            for i in 0..40 {
                one(&mut l, "exec", json!({ "command": between }), &format!("text {i}\nExit code: 0"));
                failing(&mut l, run, &test(i));
            }
            assert_eq!(l.rounds_left(), 0, "{between}");
        }
        // The same step again and again ends as ever.
        for (step, failed) in [("python fix.py", true), ("sed -i 's/a/b/' src/a.rs", false)] {
            let mut l = Ledger::new(40, false);
            let end = (1..30).find(|_| {
                let first = one(&mut l, "exec", json!({ "command": step }), "(no output)\nExit code: 0");
                let then = if failed { failing(&mut l, "cargo test", "3 failed\nerror: test failed\nExit code: 101") } else { one(&mut l, "exec", json!({"command": "cargo check"}), "(no output)\nExit code: 0") };
                matches!(first, Verdict::Stop(_)) || matches!(then, Verdict::Stop(_))
            });
            assert_eq!(end, Some(8), "{step}");
        }
        let mut l = Ledger::new(40, false);
        let both = json!({ "command": "sed -i 's/a/b/' src/a.rs && cargo check" });
        assert!((0..8).any(|_| matches!(one(&mut l, "exec", both.clone(), "(no output)\nExit code: 0"), Verdict::Stop(_))));
    }

    /// Small steps with a check behind each: nobody has to look for a fault then.
    #[test]
    fn a_check_that_passes_may_always_say_the_same() {
        let mut l = Ledger::new(40, false);
        for i in 0..45 {
            edit(&mut l, i);
            let out = format!("(no output)\nExit code: 0\nElapsed: {i}.1s");
            assert_eq!(one(&mut l, "exec", json!({"command": "cargo check --quiet"}), &out), Verdict::Ok, "{i}");
        }
        let mut l = Ledger::new(40, false);
        for i in 0..8 {
            edit(&mut l, i);
            assert_eq!(one(&mut l, "exec", json!({"command": "pytest -q"}), &format!("12 passed in 0.{i}s\nExit code: 0")), Verdict::Ok, "{i}");
            assert_eq!(one(&mut l, "exec", json!({"command": "rm -rf out"}), "(no output)\nExit code: 0"), Verdict::Ok, "{i}");
            assert_eq!(one(&mut l, "read_file", json!({"path": "other.rs"}), "text"), Verdict::Ok, "{i}");
        }
        // A program that goes on printing the wrong thing is worth a word.
        let mut l = Ledger::new(40, false);
        let mut told = Vec::new();
        for i in 0..7 {
            edit(&mut l, i);
            if let Verdict::Nudge(t) = one(&mut l, "exec", json!({"command": "node app.js"}), "total: 0\nExit code: 0") {
                told.push(t);
            }
        }
        assert!(told.len() == 1 && told[0].contains("may not reach what runs") && told[0].contains("If this is what it should say, go on"), "{told:?}");
    }

    #[test]
    fn waiting_has_more_patience() {
        let mut l = Ledger::new(40, false);
        for i in 1..=29 {
            let v = one(&mut l, "exec_session", json!({"session_id": "s1"}), &format!("still running for {i} s"));
            match i {
                10 | 20 => assert!(matches!(v, Verdict::Nudge(ref t) if t.contains("not moving")), "{i}: {v:?}"),
                _ => assert_eq!(v, Verdict::Ok, "{i}"),
            }
        }
        assert!(matches!(one(&mut l, "exec_session", json!({"session_id": "s1"}), "still running for 31 s"), Verdict::Stop(_)));
        // A poll that moves is fine for ever.
        let mut l = Ledger::new(40, false);
        for i in 0..60 {
            assert_eq!(one(&mut l, "exec_session", json!({"session_id": "s1"}), &format!("Compiling {i}/300")), Verdict::Ok);
        }
    }

    #[test]
    fn guessing_paths_is_stopped() {
        let mut l = Ledger::new(40, false);
        let mut levels = Vec::new();
        for i in 1..=11 {
            match one(&mut l, "read_file", json!({"path": format!("src/f{i}.rs")}), &format!("Error: \"src/f{i}.rs\" does not exist")) {
                Verdict::Nudge(t) => {
                    assert!(t.contains("Stop guessing"), "{t}");
                    levels.push(i)
                }
                Verdict::Stop(_) => levels.push(100 + i),
                Verdict::Ok => {}
            }
        }
        assert_eq!(levels, [4, 7, 111]);
    }

    #[test]
    fn looking_in_vain_is_flat() {
        let mut l = Ledger::new(40, false);
        let mut said = Vec::new();
        for i in 1..=14 {
            match one(&mut l, if i % 2 == 0 { "rg" } else { "grep" }, json!({"pattern": format!("p{i}")}), "No matches found") {
                Verdict::Nudge(_) => said.push(i),
                Verdict::Stop(t) => {
                    assert!(finding(&t).ends_with("had not seen before."), "{}", finding(&t));
                    said.push(100 + i);
                    break;
                }
                Verdict::Ok => {}
            }
        }
        // The first one of each was news.
        assert_eq!(said, [7, 10, 114]);
        // Commands that print nothing still do something.
        let mut l = Ledger::new(40, false);
        for i in 0..30 {
            assert_eq!(one(&mut l, "exec", json!({"command": format!("mkdir d{i}")}), "Exit code: 0"), Verdict::Ok);
        }
    }

    #[test]
    fn the_end_is_announced_once() {
        let mut l = Ledger::new(6, true);
        let said: Vec<u32> = (1..=6).filter(|i| matches!(one(&mut l, "exec", json!({"command": format!("c{i}")}), "ok"), Verdict::Nudge(t) if t.contains("more round"))).collect();
        assert_eq!(said, [4]);
        assert_eq!(l.rounds_left(), 0);
        l.grant(3);
        assert_eq!(l.rounds_left(), 3);
        l.new_input();
        assert_eq!(l.rounds_left(), 6);
    }

    #[test]
    fn reading_again_what_was_cut_away_is_work() {
        let read = |l: &mut Ledger, i: usize| one(l, "read_file", json!({"path": format!("src/f{i}.rs")}), &format!("text of {i}"));
        let mut l = Ledger::new(40, false);
        for i in 0..12 {
            assert_eq!(read(&mut l, i), Verdict::Ok);
        }
        let left = l.rounds_left();
        l.forgot();
        for i in 0..12 {
            assert_eq!(read(&mut l, i), Verdict::Ok, "{i}");
        }
        assert_eq!((l.rounds_left(), l.used()), (left, 24));
        // Without the cut it is a circle, and after it a third time as well.
        let said: Vec<bool> = (0..12).map(|i| read(&mut l, i) != Verdict::Ok).collect();
        assert!(said[4] && said[11], "{said:?}");
        // What keeps failing keeps counting.
        let mut l = Ledger::new(40, false);
        let fails = |l: &mut Ledger, i: usize| one(l, "read_file", json!({"path": format!("x{i}")}), &format!("Error: \"x{i}\" does not exist"));
        (0..3).for_each(|i| drop(fails(&mut l, i)));
        l.forgot();
        assert!(matches!(fails(&mut l, 3), Verdict::Nudge(t) if t.contains("failed 4 times")));
    }

    /// Six files that never change, in a window that holds fewer: the cuts come
    /// every few rounds.
    #[test]
    fn a_circle_is_a_circle_although_the_window_is_small() {
        let read = |l: &mut Ledger, i: usize| one(l, "read_file", json!({"path": format!("f{i}")}), &format!("text of {i}"));
        for every in [1_000, 2, 4, 7] {
            let mut l = Ledger::new(100, false);
            let end = (0..200).find(|i| {
                if i % every == every - 1 {
                    l.forgot();
                }
                matches!(read(&mut l, i % 6), Verdict::Stop(_))
            });
            assert!(end.is_some_and(|i| i < 60), "a cut every {every} rounds: {end:?}");
        }
        // Long work is cut many times, too: each time something new was done.
        let mut l = Ledger::new(40, false);
        for i in 0..45 {
            for f in 0..3 {
                assert_eq!(read(&mut l, f), Verdict::Ok, "{i}");
            }
            if i % 2 == 0 {
                edit(&mut l, i);
            } else {
                one(&mut l, "exec", json!({"command": "cargo test"}), &format!("{i} of 45 pass"));
            }
            l.forgot();
        }
        assert_eq!((l.used(), l.rounds_left()), (180, 20));
    }

    #[test]
    fn different_errors_of_a_script_are_not_the_same_failure() {
        let run = |l: &mut Ledger, i: usize, error: &str| {
            let args = json!({"command": format!("python try{i}.py")});
            let out = format!("Traceback (most recent call last):\n  File \"try{i}.py\", line {i}, in <module>\n{error}\n\nExit code: 1\nElapsed: 0.{i}s");
            l.round(&[CallOutcome { is_error: true, ..call("exec", &args, &out) }])
        };
        let mut l = Ledger::new(40, false);
        for (i, e) in ["NameError: name 'x' is not defined", "TypeError: unsupported operand", "KeyError: 'a'", "ValueError: bad literal", "ImportError: cannot import", "IndexError: out of range", "ZeroDivisionError: division by zero", "AssertionError", "OSError: gone", "RuntimeError: loop", "SyntaxError: invalid syntax", "UnicodeDecodeError: charmap"].iter().enumerate() {
            assert_eq!(run(&mut l, i, e), Verdict::Ok, "{e}");
        }
        // The same one is, and it is named.
        let mut l = Ledger::new(40, false);
        let said: Vec<Verdict> = (0..4).map(|i| run(&mut l, i, &format!("ModuleNotFoundError: No module named 'pandas{i}'"))).collect();
        assert!(matches!(&said[3], Verdict::Nudge(t) if t.contains("ModuleNotFoundError")), "{said:?}");
        assert_eq!(telling("(no output)\nExit code: 1"), "(no output)");
        assert_eq!(telling("Error: no such file\nmore"), "Error: no such file");
    }
}
