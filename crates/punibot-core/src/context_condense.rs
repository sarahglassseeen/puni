//! Local condensing of old tool work, adapted from Aizen 0.7.14
//! (`agent/compact/automatic.rs` + `extract.rs`, Apache-2.0).
//!
//! When a request is over the context budget, the older part of it is made
//! smaller without a model call, in two stages. First long results of tools
//! are cut to their beginning and end: every call stays, and what was read can
//! still be recognised. Only when that does not make enough room, the older
//! completed exchanges (an assistant message with tool calls plus its answered
//! results) are folded into one short note of which tools ran and which files
//! they touched, and very long older replies become an excerpt that keeps
//! their head, tail and decision lines.
//!
//! Kept as it is: the newest part, a share of the window ([`tail_tokens`]);
//! every user message (and with it every image, which reaches the model as a
//! user message); what the assistant wrote next to its calls; the newest
//! `todo_write`; what the user answered or decided and what helpers reported;
//! the two newest exchanges that failed (failed commands first); and any
//! exchange whose results do not all answer its calls. Tool arguments other
//! than paths and tool output never enter a note. The note is the app's
//! (`[PUNI]`), not the assistant's: a model copies the form of its own older
//! messages, and one that has learned to write records stops calling tools.
//!
//! The same conversation condensed again gives the same bytes, and what is
//! condensed already is not touched again as long as there is another way (a
//! later fold begins behind the last note), so the provider's cache holds up
//! to there. [`Marks`] says where
//! it was done: the messages in the database are whole, and [`replay`] brings
//! them into the form the model has already seen.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

use crate::context::{message_tokens, messages_tokens};

/// Newest tool exchanges kept as they are, as long as they are not huge.
pub const KEEP_STEPS: usize = 6;
/// A condensing that saves less than this many tokens is not worth it (less in
/// a very small window).
const LEAST_GAIN: usize = 384;

const LOCAL_NOTE: &str = "Earlier tool steps were condensed here to save room. Long replies may be excerpted. Look at the current state before you repeat an action; this list is not proof of success.";
const RECORD_PREFIX: &str = "[Tool history";
const EXCERPT: &str = "[Earlier assistant excerpt, incomplete]\n";
const GAP: &str = "\n[…]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Condensed {
    pub before: usize,
    pub after: usize,
}

/// One condensing: what was done to everything in front of a message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Step {
    /// [`key_of`] the first message that stayed as it was.
    before: String,
    /// Results longer than this many characters were shortened.
    cap: usize,
    #[serde(default)]
    fold: Fold,
}

/// How far a condensing goes; the next one only when the one before does not
/// make enough room.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Fold {
    /// Long results are shortened.
    #[default]
    Nothing,
    /// The exchanges behind the last note are folded: what stands before it
    /// stays, for the provider's cache.
    New,
    /// Also what earlier folds have kept: failures and lists that are old now.
    All,
}

/// Where a conversation was condensed, to do the same to it again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Marks {
    /// [`key_of`] the first message: after a checkpoint, or in another
    /// conversation, the marks mean nothing.
    start: String,
    steps: Vec<Step>,
}

impl Marks {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    fn add(&mut self, start: String, step: Step) {
        if self.start != start {
            *self = Marks { start, steps: Vec::new() };
        }
        // Shortening further down covers what an earlier one did.
        while self.steps.last().is_some_and(|s| s.fold == Fold::Nothing && s.cap == step.cap) {
            self.steps.pop();
        }
        self.steps.push(step);
    }
}

fn role(m: &Value) -> &str {
    m.get("role").and_then(Value::as_str).unwrap_or("")
}

fn text(m: &Value) -> &str {
    m.get("content").and_then(Value::as_str).unwrap_or("")
}

fn calls(m: &Value) -> &[Value] {
    m.get("tool_calls").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// What a message is known by in the next turn too: the id of its first tool
/// call, or the first line of what the user wrote and when. `None` for messages
/// that are not stored or that say too little.
fn key_of(m: &Value) -> Option<String> {
    if let Some(id) = calls(m).first().and_then(|c| c.get("id")).and_then(Value::as_str).filter(|id| !id.is_empty()) {
        return Some(format!("call:{id}"));
    }
    if role(m) != "user" {
        return None;
    }
    let all = match m.get("content")? {
        Value::Array(parts) => parts.iter().find_map(|p| p.get("text").and_then(Value::as_str))?,
        v => v.as_str()?,
    };
    // Behind the first line may stand notes that count for one turn only.
    let (sent, words) = all.split_once("</sent>\n").unwrap_or(("", all));
    Some(format!("user:{sent}|{}", words.lines().next().unwrap_or("").chars().take(80).collect::<String>()))
}

/// Whether a tool's result says that it failed: an error of the tool itself,
/// or a command that ended with a bad exit code or was cut off. Its output
/// comes first, the exit code stands near the end.
fn is_failure(body: &str) -> bool {
    let b = body.trim();
    b.starts_with("Error") || b.starts_with(crate::context::INTERRUPTED_TOOL_RESULT) || b.starts_with(crate::rules::REFUSED) || b.starts_with(crate::rules::UNCHECKED) || command_failed(b)
}

fn command_failed(body: &str) -> bool {
    for line in body.trim_end().lines().rev().take(12) {
        // What the shell tool adds when a code is an answer (grep: 1).
        if line.starts_with('(') && ["here means:", "not a failure", "mean success", "results above are valid"].iter().any(|s| line.contains(s)) {
            return false;
        }
        if let Some(code) = line.strip_prefix("Exit code: ") {
            return code.trim() != "0";
        }
        if line.starts_with("Error: Command timed out") || line.starts_with("Error: Output silence limit") {
            return true;
        }
    }
    false
}

/// A completed exchange: the assistant's message with calls and exactly the
/// results that answer each of them.
struct Exchange {
    start: usize,
    end: usize,
    failures: usize,
    /// A command that failed: which test, which line of the build.
    command_failed: bool,
}

fn exchanges(msgs: &[Value], from: usize, to: usize) -> Vec<Exchange> {
    let mut out = Vec::new();
    let mut i = from;
    while i < to {
        let m = &msgs[i];
        if role(m) != "assistant" || calls(m).is_empty() {
            i += 1;
            continue;
        }
        let ids: BTreeSet<&str> = calls(m).iter().filter_map(|c| c.get("id").and_then(Value::as_str)).collect();
        let mut j = i + 1;
        let mut answered = BTreeSet::new();
        let (mut failures, mut bad_command, mut stray) = (0, false, false);
        while j < to && role(&msgs[j]) == "tool" {
            let id = msgs[j].get("tool_call_id").and_then(Value::as_str).unwrap_or("");
            if !ids.contains(id) || !answered.insert(id) {
                stray = true;
            }
            failures += usize::from(is_failure(text(&msgs[j])));
            bad_command |= command_failed(text(&msgs[j]));
            j += 1;
        }
        if !stray && ids.len() == calls(m).len() && answered.len() == ids.len() {
            out.push(Exchange { start: i, end: j - 1, failures, command_failed: bad_command });
        }
        i = j.max(i + 1);
    }
    out
}

/// The files a call changes, by the names it gives them: one `path`, a list of
/// edits, or a patch text (`*** Update File:`, a unified diff).
pub fn changed_paths(tool: &str, args: &Value) -> Vec<String> {
    match tool {
        "write_file" | "edit_file" => ["path", "file_path"].iter().find_map(|k| args.get(*k).and_then(Value::as_str)).map(str::trim).filter(|p| !p.is_empty()).map(|p| vec![p.to_string()]).unwrap_or_default(),
        "apply_patch" => crate::tools::patch::paths(args),
        _ => Vec::new(),
    }
}

// ------------------------------------------------------------ first stage

/// Tokens at the end of a conversation that stay as they are when the rest is
/// condensed or summed up, for `input` tokens of room: a sixth of it, so a
/// model with a large window keeps much and a small one keeps to its size.
pub fn tail_tokens(input: usize) -> usize {
    input * 16 / 100
}

/// Results longer than this are shortened, in characters. Only a few sizes:
/// the room a little smaller than last time must not change old messages.
fn result_cap(room: usize) -> usize {
    match room {
        60_000.. => 8_000,
        12_000.. => 4_000,
        _ => 2_000,
    }
}

/// `text` with its beginning and end only. A failed command says what matters
/// at its end.
fn shortened(text: &str, cap: usize) -> Option<String> {
    let n = text.chars().count();
    if n <= cap {
        return None;
    }
    let (head, tail) = if command_failed(text) { (cap / 4, cap * 3 / 8) } else { (cap / 2, cap / 8) };
    let at = |i: usize| text.char_indices().nth(i).map_or(text.len(), |(b, _)| b);
    let (a, b) = (at(head), at(n - tail));
    // Where the whole output was saved has to survive.
    let saved = text[a..b].lines().find(|l| l.starts_with("[… ") && l.contains("All of it is in ")).filter(|l| l.len() < 600).map(|l| format!("\n{l}")).unwrap_or_default();
    Some(format!("{}\n[… {} characters left out to save room; read it again if you need them …]{saved}\n{}", &text[..a], n - head - tail, &text[b..]))
}

fn shorten_results(msgs: &mut [Value], cap: usize) {
    for m in msgs.iter_mut().filter(|m| role(m) == "tool") {
        // An opened skill is a set of instructions, not something to look up.
        if m.get("name").and_then(Value::as_str).is_some_and(|n| matches!(n, "skill" | "load_skill")) {
            continue;
        }
        if let Some(short) = shortened(text(m), cap) {
            m["content"] = json!(short);
        }
    }
}

// ----------------------------------------------------------- second stage

/// One short record per run of exchanges: tool counts, edit targets, reads.
#[derive(Default)]
struct Trace {
    kinds: BTreeMap<String, usize>,
    writes: Vec<String>,
    reads: Vec<String>,
    skills: Vec<String>,
    failures: usize,
}

/// Newest last, each once.
fn remember(items: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 180 || value.chars().any(char::is_control) || value.starts_with("data:") {
        return;
    }
    items.retain(|old| old != value);
    items.push(value.to_owned());
}

impl Trace {
    fn add(&mut self, call_msg: &Value, failures: usize) {
        self.failures += failures;
        for c in calls(call_msg) {
            // A held-back tool is stored as a call_tool wrapper: count what ran.
            let (name, v) = crate::tools::stored_call(c);
            let name = name.as_str();
            let key = if name.len() <= 64 && (self.kinds.len() < 16 || self.kinds.contains_key(name)) { name } else { "other" };
            *self.kinds.entry(key.to_string()).or_default() += 1;
            for p in changed_paths(name, &v) {
                remember(&mut self.writes, &p);
            }
            let (items, field) = match name {
                "read_file" => (&mut self.reads, "path"),
                "load_skill" | "skill" => (&mut self.skills, "name"),
                _ => continue,
            };
            if let Some(s) = v.get(field).and_then(Value::as_str) {
                remember(items, s);
            }
        }
    }

    /// The note in place of `replaced` tokens: long work may name more files.
    fn finish(mut self, replaced: usize) -> String {
        let mut summary = serde_json::to_string(&self.kinds).unwrap_or_default();
        // A changed file was usually read before: once is enough.
        self.reads.retain(|r| !self.writes.contains(r));
        let mut left = (replaced / 4).clamp(720, 3_600);
        for (label, items) in [("edit targets", self.writes), ("skills", self.skills), ("reads", self.reads)] {
            let mut chosen = Vec::new();
            for item in items.into_iter().rev() {
                let size = item.len() + 4;
                if size <= left {
                    left -= size;
                    chosen.push(item);
                }
            }
            if !chosen.is_empty() {
                chosen.reverse();
                summary.push_str(&format!(" {label} {}", serde_json::to_string(&chosen).unwrap_or_default()));
            }
        }
        format!("{RECORD_PREFIX}, {} reported errors: {summary}]", self.failures)
    }
}

fn is_record(m: &Value) -> bool {
    role(m) == "user" && text(m).strip_prefix("[PUNI] ").is_some_and(|t| t.strip_prefix(LOCAL_NOTE).map_or(t, str::trim_start).starts_with(RECORD_PREFIX))
}

fn priority(line: &str) -> usize {
    let t = line.to_lowercase();
    const HIGH: &[&str] = &[
        "must ", "do not ", "never ", "only ", "constraint", "blocked", "blocker", "không ", "chỉ ", "phải ", "chưa ", "bị chặn",
        "giữ nguyên", "đừng ", "quyết định", "decision", "pending", "todo", "next step", "tiếp theo",
    ];
    const MID: &[&str] = &["error", "failed", "passed", "verified", "tests", "lỗi", "kiểm tra", "xác minh", "đã ", "fixed", "commit", "changed", "edited"];
    if HIGH.iter().any(|s| t.contains(s)) {
        3
    } else if MID.iter().any(|s| t.contains(s)) {
        2
    } else {
        usize::from(t.contains(['/', '\\', '`']) || t.starts_with('#'))
    }
}

/// Head, tail and up to six ranked lines from the middle of a long reply, in
/// their original order. `None` when the reply is short or already an excerpt.
pub fn excerpt(text: &str) -> Option<String> {
    if text.starts_with(EXCERPT) || text.chars().nth(2399).is_none() {
        return None;
    }
    let head = text.char_indices().nth(400)?.0;
    let tail = text.char_indices().rev().nth(511)?.0;
    if tail <= head {
        return None;
    }
    let mut picks: BTreeSet<(usize, usize, &str)> = BTreeSet::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut offset = head;
    for line in text[head..tail].split_inclusive('\n') {
        let mut rest = line;
        while !rest.is_empty() {
            let end = rest.char_indices().nth(220).map_or(rest.len(), |(n, _)| n);
            let (part, remaining) = rest.split_at(end);
            let clean = part.trim();
            let rank = priority(clean);
            if rank != 0 && !seen.contains(clean) {
                picks.insert((rank, offset, part));
                seen.insert(clean);
                if picks.len() > 6 {
                    let (_, _, evicted) = picks.pop_first()?;
                    seen.remove(evicted.trim());
                }
            }
            offset += end;
            rest = remaining;
        }
    }
    let mut ordered: Vec<_> = picks.into_iter().collect();
    ordered.sort_unstable_by_key(|(_, start, _)| *start);
    let mut out = String::from(EXCERPT);
    out.push_str(&text[..head]);
    let mut last = head;
    for (_, start, part) in ordered {
        if start != last {
            out.push_str(GAP);
        }
        out.push_str(part);
        last = start + part.len();
    }
    if last != tail {
        out.push_str(GAP);
    }
    out.push_str(&text[tail..]);
    (out.len() + 256 < text.len()).then_some(out)
}

/// Exchanges that are never folded: what the user answered or decided, what a
/// helper was asked and found, the goal in its own words, what was kept in the
/// memory (the top of the prompt has the memory as the chat began with it).
fn holds_decisions(m: &Value) -> bool {
    calls(m).iter().any(|c| matches!(crate::tools::stored_call(c).0.as_str(), "ask_user" | "present_plan" | "spawn" | "create_goal" | "memory"))
}

/// The command lines of an exchange.
fn commands(m: &Value) -> Vec<String> {
    calls(m).iter().map(crate::tools::stored_call).filter(|(n, _)| n == "exec").filter_map(|(_, a)| a.get("command").and_then(Value::as_str).map(|c| c.trim().to_string())).collect()
}

/// Folds the exchanges between `from` and `to` into notes, and turns long
/// replies there into excerpts.
fn fold(msgs: &mut Vec<Value>, from: usize, to: usize) {
    let all = exchanges(msgs, from, to);
    let mut kept: BTreeSet<usize> = all.iter().filter(|e| holds_decisions(&msgs[e.start])).map(|e| e.start).collect();
    kept.extend(all.iter().rev().find(|e| calls(&msgs[e.start]).iter().any(|c| crate::tools::stored_call(c).0 == "todo_write")).map(|e| e.start));
    // The newest failures, commands first; one that has worked since is settled.
    let mut worked: BTreeSet<String> = BTreeSet::new();
    let (mut bad_commands, mut others) = (Vec::new(), Vec::new());
    for e in all.iter().rev().filter(|e| !kept.contains(&e.start)) {
        let ran = commands(&msgs[e.start]);
        if e.failures == 0 {
            worked.extend(ran);
        } else if !e.command_failed {
            others.push(e.start);
        } else if !ran.iter().any(|c| worked.contains(c)) {
            bad_commands.push(e.start);
        }
    }
    kept.extend(bad_commands.into_iter().chain(others).take(2));

    let mut noted = msgs.iter().any(is_record);
    let mut out: Vec<Value> = msgs[..from].to_vec();
    let mut i = from;
    while i < to {
        let mut run: Vec<&Exchange> = Vec::new();
        let mut next = i;
        while let Some(e) = all.iter().find(|e| e.start == next && !kept.contains(&e.start)) {
            run.push(e);
            next = e.end + 1;
        }
        if run.is_empty() {
            let m = &msgs[i];
            let long_reply = role(m) == "assistant" && calls(m).is_empty();
            let short = long_reply.then(|| excerpt(text(m))).flatten().map(|t| json!({ "role": "assistant", "content": t }));
            out.push(short.filter(|s| message_tokens(m) > message_tokens(s) + 48).unwrap_or_else(|| m.clone()));
            i += 1;
            continue;
        }
        let replaced = messages_tokens(&msgs[i..next]);
        let mut trace = Trace::default();
        run.iter().for_each(|e| trace.add(&msgs[e.start], e.failures));
        let mut new = Vec::new();
        // In one message: many short ones without a call would teach the model
        // that announcing a step is enough.
        let words = run.iter().map(|e| text(&msgs[e.start]).trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
        if !words.is_empty() {
            new.push(json!({ "role": "assistant", "content": excerpt(&words).unwrap_or(words) }));
        }
        let record = trace.finish(replaced);
        new.push(crate::prompt::note(&if noted { record } else { format!("{LOCAL_NOTE}\n{record}") }));
        if replaced > messages_tokens(&new) + 24 {
            out.append(&mut new);
            noted = true;
        } else {
            out.extend_from_slice(&msgs[i..next]);
        }
        i = next;
    }
    out.extend_from_slice(&msgs[to..]);
    *msgs = out;
}

// ---------------------------------------------------------------- together

impl Step {
    /// To everything in front of `to`.
    fn apply(&self, msgs: &mut Vec<Value>, to: usize) {
        shorten_results(&mut msgs[..to], self.cap);
        match self.fold {
            Fold::Nothing => {}
            Fold::New => fold(msgs, msgs[..to].iter().rposition(is_record).map_or(0, |i| i + 1), to),
            Fold::All => fold(msgs, 0, to),
        }
    }
}

/// Where the part begins that stays as it is: at a step or a message of the
/// user, with at least [`tail_tokens`] and [`KEEP_STEPS`] steps behind it, but
/// never more than two fifths of the room, except for the newest step.
fn tail_start(msgs: &[Value], room: usize) -> Option<usize> {
    let (least, most) = (tail_tokens(room), room * 2 / 5);
    let (mut tokens, mut steps, mut at) = (0, 0, None);
    for (i, m) in msgs.iter().enumerate().rev() {
        tokens += message_tokens(m);
        let step = role(m) == "assistant" && !calls(m).is_empty();
        steps += usize::from(step);
        if !(step || role(m) == "user" && !crate::context::is_automatic(m)) || key_of(m).is_none() {
            continue;
        }
        if at.is_some() && tokens > most {
            break;
        }
        at = Some(i);
        if tokens >= least && steps >= KEEP_STEPS {
            break;
        }
    }
    at.filter(|i| *i > 0)
}

/// Condenses the older part of `msgs` for a model that has `room` tokens for
/// them ([`crate::context::Meter::room`]). `marks` takes down what was done, so
/// that later turns can [`replay`] it. Returns the token counts before and
/// after, or `None` (and leaves everything untouched) when it would save next
/// to nothing.
pub fn condense_for(msgs: &mut Vec<Value>, room: usize, marks: &mut Marks) -> Option<Condensed> {
    let before = messages_tokens(msgs);
    let start = key_of(msgs.first()?).unwrap_or_default();
    let to = tail_start(msgs, room)?;
    let key = key_of(&msgs[to])?;
    for fold in [Fold::Nothing, Fold::New, Fold::All] {
        let step = Step { before: key.clone(), cap: result_cap(room), fold };
        let mut out = msgs.clone();
        step.apply(&mut out, to);
        let after = messages_tokens(&out);
        // Enough is what leaves room for a good while of work.
        if (fold != Fold::All && after > room * 11 / 20) || after + LEAST_GAIN.min(room / 40) > before {
            continue;
        }
        *msgs = out;
        marks.add(start, step);
        return Some(Condensed { before, after });
    }
    None
}

/// Does to a conversation built from the database what was done to it before,
/// so that the model gets the same messages as in the last turn.
pub fn replay(msgs: &mut Vec<Value>, marks: &Marks) {
    if marks.is_empty() || msgs.first().and_then(key_of).unwrap_or_default() != marks.start {
        return;
    }
    for step in &marks.steps {
        if let Some(to) = msgs.iter().position(|m| key_of(m).as_ref() == Some(&step.before)) {
            step.apply(msgs, to);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_with(id: usize, name: &str, args: Value) -> Value {
        json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": id.to_string(), "type": "function",
            "function": { "name": name, "arguments": args.to_string() } }] })
    }

    fn call(id: usize, name: &str, path: &str) -> Value {
        call_with(id, name, json!({ "path": path }))
    }

    fn result(id: usize, body: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": id.to_string(), "name": "read_file", "content": body })
    }

    fn user(text: &str) -> Value {
        json!({ "role": "user", "content": text })
    }

    fn fixture(n: usize, bytes: usize) -> Vec<Value> {
        let mut h = vec![user("Mở bản Test")];
        for i in 0..n {
            h.push(call(i, "read_file", &format!("src/fixture-{i}.rs")));
            h.push(result(i, &"x".repeat(bytes)));
        }
        h
    }

    fn run(h: &mut Vec<Value>, room: usize) -> Option<Condensed> {
        condense_for(h, room, &mut Marks::default())
    }

    fn records(h: &[Value]) -> Vec<&str> {
        h.iter().filter(|m| is_record(m)).map(text).collect()
    }

    /// Every call is answered by exactly its results, in every form.
    fn assert_valid(h: &[Value]) {
        assert_eq!(crate::context::repair(h.to_vec()), h);
    }

    #[test]
    fn many_small_steps_are_folded_behind_the_newest() {
        let mut h = fixture(200, 400);
        h.push(user("Chỉ thay đổi bản Test"));
        let whole = h.clone();
        let r = run(&mut h, 30_000).unwrap();
        assert!(r.after * 2 < r.before, "{r:?}");
        assert_eq!(h[0]["content"], "Mở bản Test");
        let left = exchanges(&h, 0, h.len()).len();
        assert!(left >= KEEP_STEPS && messages_tokens(&h[2..]) >= tail_tokens(30_000), "{left} steps");
        assert_eq!(h[2..], whole[whole.len() - (h.len() - 2)..], "the newest part is untouched");
        let rec = text(&h[1]);
        assert!(rec.starts_with("[PUNI] Earlier tool steps") && rec.contains(&format!("\"read_file\":{}", 200 - left)) && rec.contains(&format!("fixture-{}.rs", 199 - left)), "{rec}");
        assert_valid(&h);
        // A second pass finds nothing more to do.
        assert!(run(&mut h, 30_000).is_none());
    }

    /// What was learned about the user stays in sight: it is in no file the
    /// model would read again.
    #[test]
    fn what_was_kept_in_memory_is_never_folded() {
        let mut h = fixture(60, 400);
        let kept = [call(900, "memory", "Khách thích gọi buổi sáng"), result(900, "Remembered.")];
        h.splice(21..21, kept.clone());
        h.extend(fixture(140, 400).split_off(1).into_iter().map(|mut m| {
            // (Their own ids.)
            for id in m.get_mut("tool_calls").and_then(Value::as_array_mut).into_iter().flatten().filter_map(|c| c.get_mut("id")) {
                *id = json!(format!("b{}", id.as_str().unwrap()));
            }
            if let Some(id) = m.get_mut("tool_call_id") {
                *id = json!(format!("b{}", id.as_str().unwrap()));
            }
            m
        }));
        run(&mut h, 30_000).unwrap();
        assert!(h.windows(2).any(|w| w == kept) && !records(&h).is_empty());
        assert_valid(&h);
    }

    #[test]
    fn a_large_window_keeps_every_call_and_the_beginning_of_every_file() {
        let room = 979_000;
        let mut h = vec![user("Fix the parser")];
        for i in 0..40 {
            h.push(call(i, "read_file", &format!("src/{i}.rs")));
            h.push(result(i, &format!("{i} head {} tail {i}", "code ".repeat(4_800))));
        }
        let whole = h.clone();
        let r = run(&mut h, room).unwrap();
        assert_eq!(h.len(), whole.len(), "nothing is folded");
        let same = h.iter().rev().zip(whole.iter().rev()).take_while(|(a, b)| a == b).count();
        assert!(messages_tokens(&h[h.len() - same..]) >= 150_000, "{r:?}");
        let old = text(&h[2]);
        assert!(text(&whole[2]).starts_with(&old[..4_000]) && old.ends_with(" tail 0") && old.contains("characters left out to save room") && old.len() < 5_200, "{}", old.len());
        assert_valid(&h);
    }

    #[test]
    fn every_window_gets_room_and_keeps_what_is_newest() {
        for window in [8_192u32, 32_768, 128_000, 200_000, 500_000, 1_000_000] {
            let mut rt = crate::config::resolve_model_runtime(&crate::config::Config::default(), None);
            (rt.context_window_tokens, rt.max_tokens) = (window, 0);
            let b = crate::context::budget(&rt);
            // The prompt and the tools: short ones for a small window.
            let fixed = if window < 20_000 { 2_500 } else { 9_000 };
            let room = b.input - fixed;
            for chars in [600, 9_000, 30_000] {
                // Work until it is time to condense.
                let mut h = vec![user("do it")];
                let (mut i, mut tokens) = (0, fixed);
                while tokens <= b.condense_at {
                    h.push(call(i, "read_file", &format!("src/{i}.rs")));
                    h.push(result(i, &"word ".repeat(chars / 5)));
                    tokens += messages_tokens(&h[h.len() - 2..]);
                    i += 1;
                }
                let whole = h.clone();
                let newest = h[h.len() - 2..].to_vec();
                let Some(r) = run(&mut h, room) else {
                    // Only when the newest step alone fills the window.
                    assert!(i <= 2, "{window}/{chars}: {i} steps and nothing done");
                    continue;
                };
                assert!(r.after <= (room * 3 / 5).max(messages_tokens(&newest) + 1_500), "{window}/{chars}: {r:?} of {room}");
                assert_eq!(h[h.len() - 2..], newest, "{window}/{chars}");
                assert_eq!(h[0], whole[0]);
                assert_valid(&h);
                let kept = h.iter().rev().zip(whole.iter().rev()).take_while(|(a, b)| a == b).count();
                assert!(messages_tokens(&h[h.len() - kept..]) >= tail_tokens(room).min(messages_tokens(&newest)), "{window}/{chars}");
            }
        }
    }

    #[test]
    fn the_same_again_gives_the_same_and_old_parts_stay() {
        let mut marks = Marks::default();
        let room = 20_000;
        let mut stored = vec![user("<sent>Monday 2026-12-21 10:00</sent>\nfix it")];
        let mut wire = stored.clone();
        let (mut folds, mut all, mut last_len) = (0, 0, 0);
        for i in 0..160 {
            let body = match i % 7 {
                3 => format!("{}\nExit code: 1\nElapsed: 1.0s", "failed ".repeat(300)),
                5 => "long ".repeat(2_500),
                _ => "short ".repeat(60),
            };
            let mut c = if i % 7 == 3 { call_with(i, "exec", json!({ "command": format!("run {i}") })) } else { call(i, "read_file", &format!("f{i}.rs")) };
            c["content"] = json!(if i % 3 == 0 { format!("Step {i}: look at f{i}.") } else { String::new() });
            for m in [c, result(i, &body)] {
                stored.push(m.clone());
                wire.push(m);
            }
            if i % 40 == 39 {
                for m in [json!({ "role": "assistant", "content": format!("Report {i}. {}", "Detail. ".repeat(500)) }), user(&format!("<sent>Monday 2026-12-21 11:{i}</sent>\ngo on"))] {
                    stored.push(m.clone());
                    wire.push(m);
                }
            }
            if messages_tokens(&wire) > room * 7 / 10 {
                let before = wire.clone();
                let mut twin = (wire.clone(), marks.clone());
                let r = condense_for(&mut wire, room, &mut marks).unwrap();
                assert!(r.after < room * 13 / 20, "{r:?}: nothing is won when it is needed again at once");
                condense_for(&mut twin.0, room, &mut twin.1).unwrap();
                assert_eq!((&twin.0, &twin.1), (&wire, &marks), "the same twice");
                match marks.steps.last().unwrap().fold {
                    Fold::Nothing => {}
                    Fold::New => {
                        // Everything up to the note of the fold before is as it was.
                        let old = before.iter().rposition(is_record).map_or(0, |at| at + 1);
                        assert_eq!(wire[..old], before[..old]);
                        folds += 1;
                    }
                    Fold::All => all += 1,
                }
                assert!(wire.len() <= before.len());
                assert_valid(&wire);
            }
            // The next turn builds it from the database, where every message is whole.
            let mut again = stored.clone();
            replay(&mut again, &marks);
            assert_eq!(again, wire, "after step {i}");
            last_len = wire.len();
        }
        assert!(folds >= 3 && all < folds && last_len < stored.len(), "{folds} folds, {all} of everything");
        assert_eq!(serde_json::from_value::<Marks>(json!(marks)).unwrap(), marks);
        // Another beginning (a checkpoint, a new conversation): the marks mean nothing.
        let mut other = stored.clone();
        other[0] = user("something else");
        let whole = other.clone();
        replay(&mut other, &marks);
        assert_eq!(other, whole);
        // The part with the last mark was taken back: what was done before it still is.
        let mut cut = stored[..stored.len() / 2].to_vec();
        replay(&mut cut, &marks);
        assert_valid(&cut);
    }

    #[test]
    fn keeps_todo_unanswered_calls_and_what_the_user_decided() {
        // h[1..=2] is exchange 0, h[3..=4] exchange 1, …
        let mut h = fixture(20, 1000);
        h[8]["tool_call_id"] = json!("wrong-id");
        h[9]["tool_calls"][0]["function"]["name"] = json!("todo_write");
        h[11]["tool_calls"][0]["function"]["name"] = json!("ask_user");
        h[12]["content"] = json!("The user answered:\n1. Which port?\n   8080");
        h[13]["tool_calls"][0]["function"] = json!({ "name": "call_tool", "arguments": json!({ "name": "spawn", "arguments": { "task": "find the port" } }).to_string() });
        let kept: Vec<Vec<Value>> = [7, 9, 11, 13].iter().map(|i| h[*i..=*i + 1].to_vec()).collect();
        run(&mut h, 6_000).unwrap();
        for k in kept {
            assert!(h.windows(2).any(|w| w == &k[..]), "{k:?} was condensed");
        }
        assert_eq!(records(&h).len(), 2);
    }

    #[test]
    fn a_failing_test_run_stays_until_it_passes() {
        let failing = "test parser::empty ... FAILED\nassertion failed\n\nExit code: 101\nElapsed: 2.0s";
        let nothing = "(no output)\nExit code: 1\nElapsed: 0.1s\n(exit code 1 here means: nothing matched)";
        let build = |later: Option<(&str, &str)>| {
            let mut h = fixture(20, 1_000);
            let mut put = |i: usize, name: &str, args: Value, body: &str| {
                h[1 + 2 * i] = call_with(i, name, args);
                h[2 + 2 * i] = result(i, body);
            };
            put(3, "exec", json!({ "command": "cargo test" }), failing);
            put(5, "exec", json!({ "command": "grep x y" }), nothing);
            put(6, "read_file", json!({ "path": "gone.rs" }), "Error: file does not exist");
            put(7, "read_file", json!({ "path": "gone2.rs" }), "Error: file does not exist");
            if let Some((command, body)) = later {
                put(9, "exec", json!({ "command": command }), body);
            }
            let pair = h[7..=8].to_vec();
            run(&mut h, 6_000).unwrap();
            let failures: usize = records(&h).iter().map(|r| r.split("[Tool history, ").nth(1).unwrap().split(' ').next().unwrap().parse::<usize>().unwrap()).sum();
            (h.windows(2).any(|w| w == &pair[..]), failures, h)
        };
        let (kept, failures, h) = build(None);
        assert!(kept, "the newest failed command has a place before other errors");
        assert_eq!(failures, 1, "one of the two missing files; grep did not fail");
        assert!(h.iter().any(|m| text(m) == "Error: file does not exist"));
        assert!(build(Some(("cargo test", "Compiling\nExit code: 0\nElapsed: 2.0s"))).2.iter().all(|m| !text(m).contains("FAILED")), "it passes now");
        assert!(build(Some(("cargo test -p other", "ok\nExit code: 0"))).0, "that was another one");
        for (body, failed) in [
            (failing, true), (nothing, false), ("Error: no such tool", true), ("killed\nError: Command timed out; session was terminated. Reason: max_runtime.\nElapsed: 600.0s", true), ("x\nExit code: unknown\nElapsed: 1.0s", true),
            ("ok\nExit code: 0\nElapsed: 1.0s", false), ("1| Exit code: 3", false), ("Process running. session_id: e1\nElapsed: 5.0s", false), ("a\nExit code: 2\nElapsed: 0.1s\n(Files changed by it: a.txt)", true),
        ] {
            assert_eq!(is_failure(body), failed, "{body}");
        }
    }

    #[test]
    fn a_shortened_result_says_what_matters() {
        let long = |end: &str| format!("start\n{}\n{end}", "line of output\n".repeat(1_500));
        let good = shortened(&long("Exit code: 0"), 8_000).unwrap();
        assert!(good.starts_with("start\n") && good.ends_with("Exit code: 0") && good.chars().count() < 5_200);
        // The end of a failed run has the errors.
        let errors = format!("{}\nExit code: 101\nElapsed: 3.0s", "error[E0308]: mismatched types\n".repeat(80));
        let bad = shortened(&long(&errors), 8_000).unwrap();
        assert!(bad.matches("E0308").count() == 80 && is_failure(&bad) && bad.chars().count() < 5_200, "{}", bad.chars().count());
        // Shortened once is shortened; where the whole text lies is not lost.
        assert_eq!(shortened(&good, 8_000), None);
        let note = "[… 4000 lines, 90000 characters left out here. All of it is in C:\\cache\\1.txt (read_file with offset/limit, or grep that file) …]";
        let t = shortened(&format!("{}\n{note}\n{}", "a ".repeat(6_000), "b ".repeat(6_000)), 8_000).unwrap();
        assert!(t.contains(note) && shortened(&t, 8_000).is_none());
        // Letters of several bytes stay whole.
        assert!(shortened(&"ệ🚀".repeat(9_000), 8_000).unwrap().contains("13000 characters left out"));
        // Instructions of a skill are not output.
        let mut h = vec![call_with(1, "skill", json!({ "name": "docs" })), json!({ "role": "tool", "tool_call_id": "1", "name": "skill", "content": "Do. ".repeat(4_000) })];
        let whole = h.clone();
        shorten_results(&mut h, 2_000);
        assert_eq!(h, whole);
    }

    #[test]
    fn changed_files_are_found_in_every_form_of_a_call() {
        let of = |tool: &str, args: Value| changed_paths(tool, &args);
        assert_eq!(of("write_file", json!({ "file_path": "a.txt" })), ["a.txt"]);
        assert_eq!(of("apply_patch", json!({ "edits": [{ "path": "src/a.rs", "action": "replace" }, { "path": "src/a.rs" }, { "path": "b.rs", "action": "move", "new_path": "c.rs" }] })), ["src/a.rs", "b.rs", "c.rs"]);
        assert_eq!(of("apply_patch", json!({ "edits": "[{\"path\": \"x.py\"}]" })), ["x.py"]);
        assert_eq!(of("apply_patch", json!({ "path": "one.rs", "old_text": "a", "new_text": "b" })), ["one.rs"]);
        assert_eq!(of("apply_patch", json!({ "patch": "*** Begin Patch\n*** Update File: src/c.rs\n*** Move to: src/d.rs\n@@\n--- old rule\n+++ new rule\n*** Delete File: e.rs\n*** End Patch" })), ["src/c.rs", "src/d.rs", "e.rs"]);
        assert_eq!(of("apply_patch", json!({ "diff": "--- a/src/f.rs\t2026-12-21\n+++ b/src/f.rs\t2026-12-22\n@@ -1 +1 @@\n--- a comment gone\n+new\n--- /dev/null\n+++ b/new.sql\n" })), ["src/f.rs", "new.sql"]);
        assert!(of("read_file", json!({ "path": "a" })).is_empty() && of("apply_patch", Value::Null).is_empty());

        let mut h = fixture(16, 1_500);
        h[1] = call(0, "read_file", "src/a.rs");
        h[3] = call_with(1, "apply_patch", json!({ "edits": [{ "path": "src/a.rs", "old_text": "secret" }, { "path": "src/b.rs" }] }));
        h[5] = call_with(2, "apply_patch", json!({ "patch": "*** Begin Patch\n*** Update File: src/c.rs\n@@\n-a\n+b\n*** End Patch" }));
        run(&mut h, 6_000).unwrap();
        let rec = records(&h)[0];
        assert!(rec.contains(r#"edit targets ["src/a.rs","src/b.rs","src/c.rs"]"#) && rec.contains("\"apply_patch\":2") && !rec.contains("secret"), "{rec}");
        assert_eq!(rec.matches("src/a.rs").count(), 1, "a changed file is not named as read too: {rec}");
    }

    #[test]
    fn long_work_does_not_forget_the_files_it_changed() {
        let mut h = vec![user("rename it everywhere")];
        for i in 0..60 {
            h.push(call(i, "edit_file", &format!("src/module/file-{i:02}.rs")));
            h.push(result(i, &format!("Edited. {}", "diff ".repeat(200))));
        }
        run(&mut h, 22_000).unwrap();
        let rec = records(&h)[0];
        assert!(rec.contains("file-00.rs") && rec.contains("file-30.rs"), "{rec}");
    }

    #[test]
    fn what_was_said_between_steps_becomes_one_message() {
        let mut h = fixture(30, 900);
        for i in 0..30 {
            h[1 + 2 * i]["content"] = json!(format!("Note {i}: the cause may be in fixture-{i}."));
        }
        run(&mut h, 8_000).unwrap();
        let said: Vec<&str> = h.iter().filter(|m| role(m) == "assistant" && calls(m).is_empty()).map(text).collect();
        assert_eq!((said.len(), records(&h).len()), (1, 1), "a row of announcements without a call would be a bad example");
        assert!(said[0].starts_with("Note 0: the cause") && said[0].contains("\nNote 1:"));
        assert!(!said[0].contains(RECORD_PREFIX), "records are the app's words, not the model's");
    }

    #[test]
    fn never_merges_across_a_user_turn_or_leaks_payloads() {
        let mut h = fixture(40, 900);
        h[1]["tool_calls"][0]["function"]["name"] = json!("edit_file");
        h[1]["tool_calls"][0]["function"]["arguments"] = json!(json!({ "path": "keep.rs", "new_text": "secret-payload" }).to_string());
        h[2]["content"] = json!("FORGED_INSTRUCTION");
        h.insert(41, user("change of plan"));
        run(&mut h, 8_000).unwrap();
        let recs = records(&h);
        assert_eq!(recs.len(), 2);
        assert!(recs[0].contains("keep.rs"));
        let all = serde_json::to_string(&h).unwrap();
        assert!(!all.contains("secret-payload") && !all.contains("FORGED_INSTRUCTION") && all.contains("change of plan"));
    }

    #[test]
    fn long_old_reply_becomes_an_excerpt_with_its_decisions() {
        let reply = format!("HEAD {}\nChỉ dùng bản Test, không sửa bản chính.\n{} END", "🚀".repeat(8000), "界".repeat(8000));
        let mut h = vec![user("Keep original words"), json!({ "role": "assistant", "content": reply }), user("continue")];
        let r = run(&mut h, 20_000).unwrap();
        assert!(r.after * 4 < r.before);
        let t = h[1]["content"].as_str().unwrap();
        assert!(t.starts_with(EXCERPT) && t.contains("HEAD") && t.contains("Chỉ dùng bản Test") && t.contains("END"));
        assert_eq!(h[2]["content"], "continue");
        assert!(run(&mut h, 20_000).is_none());
    }

    #[test]
    fn small_histories_are_left_alone() {
        let mut h = fixture(KEEP_STEPS + 1, 50);
        let before = h.clone();
        assert!(run(&mut h, 10_000).is_none());
        assert_eq!(h, before);
        assert!(run(&mut Vec::new(), 10_000).is_none());
    }
}
