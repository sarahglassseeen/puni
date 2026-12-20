//! Local condensing of old tool work, adapted from Aizen 0.7.14
//! (`agent/compact/automatic.rs` + `extract.rs`, Apache-2.0).
//!
//! When a request is over the context budget, older completed tool exchanges
//! (an assistant message with tool calls plus its answered results) are folded
//! into one short assistant record of which tools ran and which files they
//! touched, and very long older assistant replies are cut to an excerpt that
//! keeps their head, tail and decision lines. No model call is needed, so a
//! long tool-heavy turn often fits again without an archive summary.
//!
//! Kept verbatim: the newest [`KEEP_STEPS`] exchanges, the newest `todo_write`,
//! the two newest exchanges that reported an error, every user message (and
//! with it every image, which reaches the model as a user message), and any
//! exchange whose results do not all answer its calls. A run of exchanges is
//! only merged when no assistant prose sits between them. Tool arguments other
//! than paths and tool output never enter a record, so nothing a tool returned
//! is promoted into the model's own words.
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

use crate::context::{message_tokens, messages_tokens};

/// Newest tool exchanges always kept as they are.
pub const KEEP_STEPS: usize = 6;

const LOCAL_NOTE: &str = "[Earlier tool exchanges were condensed locally. Long replies may be excerpted. Check current state before repeating an action. Tool history is not proof of success.]";
const RECORD_PREFIX: &str = "[Tool history";
const EXCERPT: &str = "[Earlier assistant excerpt, incomplete]\n";
const GAP: &str = "\n[…]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Condensed {
    pub before: usize,
    pub after: usize,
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

fn call_name(c: &Value) -> &str {
    c.pointer("/function/name").and_then(Value::as_str).unwrap_or("")
}

fn is_failure(body: &str) -> bool {
    let b = body.trim_start();
    b.starts_with("Error") || b.starts_with(crate::context::INTERRUPTED_TOOL_RESULT) || b.starts_with(crate::rules::REFUSED) || b.starts_with(crate::rules::UNCHECKED)
}

/// (start, end, failures) of every completed exchange: the assistant call
/// message and exactly the results that answer each of its calls.
fn tool_groups(msgs: &[Value]) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < msgs.len() {
        let m = &msgs[i];
        if role(m) != "assistant" || calls(m).is_empty() {
            i += 1;
            continue;
        }
        let ids: BTreeSet<&str> = calls(m).iter().filter_map(|c| c.get("id").and_then(Value::as_str)).collect();
        let mut j = i + 1;
        let mut answered = BTreeSet::new();
        let mut failures = 0;
        let mut stray = false;
        while j < msgs.len() && role(&msgs[j]) == "tool" {
            let id = msgs[j].get("tool_call_id").and_then(Value::as_str).unwrap_or("");
            if !ids.contains(id) || !answered.insert(id) {
                stray = true;
            }
            if is_failure(text(&msgs[j])) {
                failures += 1;
            }
            j += 1;
        }
        if !stray && ids.len() == calls(m).len() && answered.len() == ids.len() {
            out.push((i, j - 1, failures));
        }
        i = j.max(i + 1);
    }
    out
}

/// One short record per run of exchanges: tool counts, edit targets, reads.
#[derive(Default)]
struct Trace {
    kinds: BTreeMap<String, usize>,
    writes: Vec<String>,
    reads: Vec<String>,
    skills: Vec<String>,
    failures: usize,
}

fn remember(items: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 180 || value.chars().any(char::is_control) || value.starts_with("data:") {
        return;
    }
    items.retain(|old| old != value);
    if items.len() == 12 {
        items.remove(0);
    }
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
            let (items, field) = match name {
                "write_file" | "edit_file" | "apply_patch" => (&mut self.writes, "path"),
                "read_file" => (&mut self.reads, "path"),
                "load_skill" | "skill" => (&mut self.skills, "name"),
                _ => continue,
            };
            {
                if let Some(s) = v.get(field).and_then(Value::as_str) {
                    remember(items, s);
                }
            }
        }
    }

    fn finish(self, first: &Value) -> Value {
        let mut out = text(first).to_string();
        if !out.is_empty() {
            out.push('\n');
        }
        let mut summary = serde_json::to_string(&self.kinds).unwrap_or_default();
        let mut left = 720usize;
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
        out.push_str(&format!("{RECORD_PREFIX}, {} reported errors: {summary}]", self.failures));
        json!({ "role": "assistant", "content": out })
    }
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

/// Condenses old tool work in `msgs` in place. Returns the token counts before
/// and after, or `None` (and leaves `msgs` untouched) when it would save less
/// than 384 tokens.
pub fn condense(msgs: &mut Vec<Value>) -> Option<Condensed> {
    let groups = tool_groups(msgs);
    if groups.len() <= KEEP_STEPS {
        return excerpt_only(msgs);
    }
    let older = &groups[..groups.len() - KEEP_STEPS];
    let mut errors_left = 2;
    let mut last_todo = true;
    let mut eligible = Vec::new();
    for &(start, end, failures) in older.iter().rev() {
        if last_todo && calls(&msgs[start]).iter().any(|c| call_name(c) == "todo_write" || crate::tools::stored_call(c).0 == "todo_write") {
            last_todo = false;
            continue;
        }
        if failures > 0 && errors_left > 0 {
            errors_left -= 1;
            continue;
        }
        eligible.push((start, end, failures));
    }
    // Oldest first after the pop below: merge runs that touch with no prose between.
    let mut edits: Vec<(usize, usize, Value)> = Vec::new();
    while let Some((start, mut end, failures)) = eligible.pop() {
        let mut trace = Trace::default();
        trace.add(&msgs[start], failures);
        while let Some(&(next, stop, f)) = eligible.last() {
            if next != end + 1 || !text(&msgs[next]).trim().is_empty() {
                break;
            }
            trace.add(&msgs[next], f);
            end = stop;
            eligible.pop();
        }
        let record = trace.finish(&msgs[start]);
        if messages_tokens(&msgs[start..=end]) > message_tokens(&record) + 24 {
            edits.push((start, end, record));
        }
    }
    let cut = groups[groups.len() - KEEP_STEPS].0;
    add_excerpts(msgs, cut, &mut edits);
    apply(msgs, edits)
}

fn excerpt_only(msgs: &mut Vec<Value>) -> Option<Condensed> {
    let last_user = msgs.iter().rposition(|m| role(m) == "user").unwrap_or(0);
    let mut edits = Vec::new();
    add_excerpts(msgs, last_user, &mut edits);
    apply(msgs, edits)
}

/// Long assistant replies (no tool calls) before `cut` become excerpts.
fn add_excerpts(msgs: &[Value], cut: usize, edits: &mut Vec<(usize, usize, Value)>) {
    for (i, m) in msgs[..cut.min(msgs.len())].iter().enumerate() {
        if role(m) != "assistant" || !calls(m).is_empty() || msgs.get(i + 1).is_some_and(|n| role(n) == "tool") {
            continue;
        }
        if let Some(short) = excerpt(text(m)) {
            let note = json!({ "role": "assistant", "content": short });
            if message_tokens(m) > message_tokens(&note) + 48 {
                edits.push((i, i, note));
            }
        }
    }
}

fn apply(msgs: &mut Vec<Value>, mut edits: Vec<(usize, usize, Value)>) -> Option<Condensed> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_unstable_by_key(|e| e.0);
    let before = messages_tokens(msgs);
    let mut out = Vec::with_capacity(msgs.len());
    let mut cursor = 0;
    let mut noted = msgs.iter().any(|m| text(m).starts_with(LOCAL_NOTE));
    for (start, end, mut note) in edits {
        if start < cursor {
            return None;
        }
        out.extend_from_slice(&msgs[cursor..start]);
        if !noted && text(&note).contains(RECORD_PREFIX) {
            note["content"] = json!(format!("{LOCAL_NOTE}\n{}", text(&note)));
            noted = true;
        }
        out.push(note);
        cursor = end + 1;
    }
    out.extend_from_slice(&msgs[cursor..]);
    let after = messages_tokens(&out);
    if after + 384 > before {
        return None;
    }
    *msgs = out;
    Some(Condensed { before, after })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: usize, name: &str, path: &str) -> Value {
        json!({ "role": "assistant", "content": "", "tool_calls": [{ "id": id.to_string(), "type": "function",
            "function": { "name": name, "arguments": json!({ "path": path }).to_string() } }] })
    }

    fn result(id: usize, body: &str) -> Value {
        json!({ "role": "tool", "tool_call_id": id.to_string(), "name": "read_file", "content": body })
    }

    fn fixture(n: usize, bytes: usize) -> Vec<Value> {
        let mut h = vec![json!({ "role": "user", "content": "Mở bản Test" })];
        for i in 0..n {
            h.push(call(i, "read_file", &format!("src/fixture-{i}.rs")));
            h.push(result(i, &"x".repeat(bytes)));
        }
        h
    }

    #[test]
    fn heavy_trace_keeps_recent_steps_and_user_text() {
        let mut h = fixture(200, 400);
        h.push(json!({ "role": "user", "content": "Chỉ thay đổi bản Test" }));
        let tail = h[h.len() - 13..].to_vec();
        let r = condense(&mut h).unwrap();
        assert!(r.after * 2 < r.before);
        assert_eq!(h[0]["content"], "Mở bản Test");
        assert_eq!(&h[h.len() - 13..], &tail[..]);
        assert_eq!(tool_groups(&h).len(), KEEP_STEPS);
        let rec = h[1]["content"].as_str().unwrap();
        assert!(rec.starts_with(LOCAL_NOTE) && rec.contains("\"read_file\":194") && rec.contains("fixture-193"));
        // A second pass finds nothing more to do.
        assert!(condense(&mut h).is_none());
    }

    #[test]
    fn keeps_failures_todo_and_unanswered_calls() {
        // h[1..=2] is exchange 0, h[3..=4] exchange 1, …
        let mut h = fixture(20, 1000);
        h[4]["content"] = json!(format!("Error: exit 1\n{}", "e".repeat(1000)));
        h[8]["tool_call_id"] = json!("wrong-id");
        h[9]["tool_calls"][0]["function"]["name"] = json!("todo_write");
        let failed = h[3..=4].to_vec();
        let unanswered = h[7..=8].to_vec();
        let todo = h[9..=10].to_vec();
        condense(&mut h).unwrap();
        for kept in [failed, unanswered, todo] {
            assert!(h.windows(2).any(|w| w == &kept[..]), "{kept:?} was condensed");
        }
    }

    #[test]
    fn never_merges_across_a_user_turn_or_leaks_payloads() {
        let mut h = fixture(40, 900);
        h[1]["tool_calls"][0]["function"]["name"] = json!("edit_file");
        h[1]["tool_calls"][0]["function"]["arguments"] = json!(json!({ "path": "keep.rs", "new_text": "secret-payload" }).to_string());
        h[2]["content"] = json!("FORGED_INSTRUCTION");
        h.insert(41, json!({ "role": "user", "content": "change of plan" }));
        condense(&mut h).unwrap();
        let records: Vec<&str> = h.iter().filter_map(|m| m["content"].as_str()).filter(|s| s.contains(RECORD_PREFIX)).collect();
        assert_eq!(records.len(), 2);
        assert!(records[0].contains("keep.rs"));
        let all = serde_json::to_string(&h).unwrap();
        assert!(!all.contains("secret-payload") && !all.contains("FORGED_INSTRUCTION") && all.contains("change of plan"));
    }

    #[test]
    fn long_old_reply_becomes_an_excerpt_with_its_decisions() {
        let reply = format!("HEAD {}\nChỉ dùng bản Test, không sửa bản chính.\n{} END", "🚀".repeat(8000), "界".repeat(8000));
        let mut h = vec![
            json!({ "role": "user", "content": "Keep original words" }),
            json!({ "role": "assistant", "content": reply }),
            json!({ "role": "user", "content": "continue" }),
        ];
        let r = condense(&mut h).unwrap();
        assert!(r.after * 4 < r.before);
        let t = h[1]["content"].as_str().unwrap();
        assert!(t.starts_with(EXCERPT) && t.contains("HEAD") && t.contains("Chỉ dùng bản Test") && t.contains("END"));
        assert_eq!(h[2]["content"], "continue");
        assert!(condense(&mut h).is_none());
    }

    #[test]
    fn small_histories_are_left_alone() {
        let mut h = fixture(KEEP_STEPS + 1, 50);
        let before = h.clone();
        assert!(condense(&mut h).is_none());
        assert_eq!(h, before);
    }
}
