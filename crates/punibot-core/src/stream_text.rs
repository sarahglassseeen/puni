//! What open and cheap models write into their answer that belongs elsewhere.
//!
//! Behind Ollama, vLLM, LM Studio or a gateway, Qwen, DeepSeek, Kimi, GLM,
//! Llama, Mistral, Gemma and gpt-oss often send as plain text what has a field
//! of its own: their reasoning ([`ThinkFilter`]), tool calls ([`call_blocks`];
//! [`CallHold`] keeps them off the screen while they stream; [`leftovers`] finds
//! what is left of broken ones) and tokens of their chat template
//! ([`strip_control_tokens`]). Some also get stuck and repeat a passage until
//! the output limit ends it ([`LoopWatch`]).
//!
//! An answer can also be ABOUT such markup. What stands in Markdown code, is
//! only mentioned in a sentence, or was read somewhere else before ([`Read`]) is
//! left as it is. Where a call may be meant or shown ([`Reading::Unclear`]) the
//! caller decides: it asks the model again before anything is changed.

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};

use crate::tools::repair::{parse_args, Parsed};

// ------------------------------------------------------------ Markdown code

/// A code fence that is open: its character, its length, and how far in it stands.
type Fence = (u8, usize, usize);

/// Blanks in front of a line; a tab counts for four.
fn indent(line: &str) -> usize {
    line.bytes().take_while(|b| matches!(b, b' ' | b'\t')).map(|b| if b == b'\t' { 4 } else { 1 }).sum()
}

/// The backticks at the end of a line that open a block behind words, with a
/// language at most: "Ví dụ: ```xml". Markdown knows no such fence, but models
/// write it.
fn glued_fence(line: &str) -> Option<usize> {
    let (mut runs, mut last, mut at) = (0, (0, 0), 0);
    while let Some(p) = line[at..].find("```").map(|p| at + p) {
        let n = line[p..].bytes().take_while(|b| *b == b'`').count();
        (runs, last, at) = (runs + 1, (p + n, n), p + n);
    }
    // An even number: the last one ends what the one before began.
    let word = line[last.0..].trim_end().bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'#' | b'.'));
    (runs % 2 == 1 && word).then_some(last.1)
}

/// The code fence that is open after `line`. One that opens may stand as far in
/// as a list puts it, also right behind the mark of the item; the one that ends
/// it stands at most three blanks further in.
fn fence_after(fence: Option<Fence>, line: &str) -> Option<Fence> {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:(?:[-*+]|\d{1,9}[.)])[ \t]+)+").unwrap());
    if !line.contains("```") && !line.contains("~~~") {
        return fence;
    }
    let marks = if fence.is_none() { MARKS.find(line).map_or(0, |m| m.end()) } else { 0 };
    let t = line[marks..].trim_start_matches([' ', '\t']);
    let c = t.as_bytes().first().copied().unwrap_or(0);
    let run = t.bytes().take_while(|b| *b == c).count();
    if !matches!(c, b'`' | b'~') || run < 3 {
        return fence.or_else(|| glued_fence(line).map(|n| (b'`', n, indent(line))));
    }
    let (deep, rest) = (indent(line).max(line.len() - t.len()), &t[run..]);
    match fence {
        None if c == b'~' || !rest.contains('`') => Some((c, run, deep)),
        Some((f, n, d)) if f == c && run >= n && deep <= d + 3 && rest.trim().is_empty() => None,
        _ => fence,
    }
}

/// Code by its blanks alone: four of them where the line before is empty or
/// such code itself. `goes_on`: the line before holds words.
fn is_far_in(line: &str, goes_on: bool) -> bool {
    !goes_on && indent(line) >= 4
}

/// `> …`: somebody else's words.
fn is_quotation(line: &str) -> bool {
    line.trim_start().starts_with('>')
}

/// Where streamed text stands: in a code block, in inline code, and what its
/// line holds so far.
#[derive(Debug, Default)]
struct Lines {
    fence: Option<Fence>,
    line: String,
    /// The line before holds words.
    goes_on: bool,
    /// Backticks that opened the inline code the text is in; 0 outside of it.
    span: usize,
    /// Backticks right before what comes next.
    ticks: usize,
}

impl Lines {
    fn push(&mut self, text: &str) {
        for piece in text.split_inclusive('\n') {
            for b in piece.bytes() {
                if b == b'`' {
                    self.ticks += 1;
                } else if self.ticks > 0 {
                    self.span = self.next_span();
                    self.ticks = 0;
                }
            }
            self.line.push_str(piece);
            if piece.ends_with('\n') {
                let fence = fence_after(self.fence, &self.line);
                let blank = self.line.trim().is_empty();
                if fence.is_some() || blank || self.in_block() {
                    self.span = 0;
                }
                self.goes_on = !blank && !is_far_in(&self.line, self.goes_on);
                self.fence = fence;
                self.line.clear();
            }
        }
    }

    fn next_span(&self) -> usize {
        match self.span {
            0 => self.ticks,
            open if open == self.ticks => 0,
            open => open,
        }
    }

    /// Nothing on this line yet but a few blanks (four would make it code).
    fn fresh(&self) -> bool {
        self.line.len() <= 3 && self.line.bytes().all(|b| b == b' ')
    }

    /// What comes next stands in a fenced code block.
    fn in_fence(&self) -> bool {
        self.fence.is_some()
    }

    /// What comes next stands in a code block of any kind, or in a quotation.
    fn in_block(&self) -> bool {
        self.in_fence() || is_far_in(&self.line, self.goes_on) || is_quotation(&self.line)
    }

    /// What comes next stands in inline code, as far as can be told before it is closed.
    fn in_span(&self) -> bool {
        self.next_span() > 0 && !self.fresh()
    }
}

/// Code blocks, quotations and inline code of a text from `from` on (a place
/// outside of code), as byte ranges in order.
fn code_ranges(text: &str, from: usize) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let (mut fence, mut at, mut paragraph) = (None, from, from);
    // The rest of a line that began before `from` says nothing by its start.
    let mut rest = from > 0 && !text[..from].ends_with('\n');
    let mut goes_on = rest;
    for line in text[from..].split_inclusive('\n') {
        let after = if rest { None } else { fence_after(fence, line) };
        let (end, blank, far_in) = (at + line.len(), line.trim().is_empty(), is_far_in(line, goes_on));
        if fence.is_some() || after.is_some() || (!blank && !rest && (far_in || is_quotation(line))) {
            inline_code(text, paragraph, at, &mut out);
            out.push((at, end));
            paragraph = end;
        } else if blank {
            inline_code(text, paragraph, at, &mut out);
            paragraph = end;
        }
        (fence, at, rest) = (after, end, false);
        goes_on = !blank && !far_in;
    }
    inline_code(text, paragraph, text.len(), &mut out);
    out
}

/// `code` spans of one paragraph: a run of backticks up to the next run of the
/// same length; without one it is text.
fn inline_code(text: &str, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
    let b = &text.as_bytes()[..to];
    let ticks = |i: usize| b[i..].iter().take_while(|c| **c == b'`').count();
    let next = |i: usize| b[i..].iter().position(|c| *c == b'`').map(|p| i + p);
    let mut i = from;
    while let Some(open) = next(i) {
        let n = ticks(open);
        i = open + n;
        let mut j = i;
        while let Some(p) = next(j) {
            j = p + ticks(p);
            if j - p == n {
                out.push((open, j));
                i = j;
                break;
            }
        }
    }
}

fn in_code(ranges: &[(usize, usize)], at: usize) -> bool {
    let i = ranges.partition_point(|r| r.1 <= at);
    ranges.get(i).is_some_and(|r| r.0 <= at)
}

fn skip_blanks(t: &str, i: usize) -> usize {
    t.len() - t[i..].trim_start().len()
}

/// Nothing but a number with a dot or a bracket, as a list has it. A year is none.
fn is_number(line: &str) -> bool {
    line.trim().strip_suffix(['.', ')']).is_some_and(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `said` ends in the mark of a list ("2. </think>" names the tag), not in the
/// end of a sentence. A number alone on its line may be a result as well ("The
/// answer is\n42. </think>"): it is such a mark when it is 1, or when a line
/// above begins with one.
fn is_item(said: &str) -> bool {
    let (above, line) = said.rsplit_once('\n').unwrap_or(("", said));
    is_number(line) && (matches!(line.trim(), "1." | "1)") || above.lines().any(|l| l.split_whitespace().next().is_some_and(is_number)))
}

/// Whether closing markup is really meant where it stands, after `said` and
/// before `after`: on its own, at the end of a line or glued to the words.
/// "… ends with </think>" in a sentence only mentions it. `None`: more of the
/// text is needed.
fn is_meant(said: &str, after: &str, last: bool) -> Option<bool> {
    const OPENS: &str = "([{<=|/\\“‘«";
    const QUOTES: &str = "\"'`*_";
    const SENTENCE_ENDS: &str = ".!?…。！？";
    const CLOSES: &str = ")]}>\"'`”’».,;:!?|/\\";
    let line = said.rsplit('\n').next().unwrap_or("");
    let mut back = line.chars().rev();
    let (before, glued) = match back.next() {
        None => (true, false),
        Some(c) if c.is_whitespace() => (!is_item(said) && line.trim_end().chars().next_back().is_none_or(|c| SENTENCE_ENDS.contains(c)), false),
        // An opening quote stands after a blank, a closing one after a word.
        Some(c) if QUOTES.contains(c) => (back.next().is_some_and(|p| !p.is_whitespace() && !OPENS.contains(p)), true),
        Some(c) => (!OPENS.contains(c), true),
    };
    if !before {
        return Some(false);
    }
    // "**</think>**" is emphasis around the name of the tag. When the marks in
    // front are a pair's second ones ("**42**</think>") they do not hold the tag.
    // (The star of a list is no such mark.)
    let marks = &line[line.trim_end_matches(['*', '_']).len()..];
    let words = line.trim_start();
    let words = words.strip_prefix("* ").unwrap_or(words);
    if !marks.is_empty() && words.matches(marks).count() % 2 == 1 {
        match after.strip_prefix(marks) {
            Some("") if !last => return None,
            // Before a letter they open the next words.
            Some(rest) if !rest.starts_with(|c: char| c.is_alphanumeric() || matches!(c, '*' | '_')) => return Some(false),
            None if !last && marks.starts_with(after) => return None,
            _ => {}
        }
    }
    let next = after.trim_start_matches([' ', '\t', '\r']);
    match next.chars().next() {
        None => last.then_some(true),
        Some('\n') => Some(true),
        Some(c) if next.len() == after.len() => Some(!CLOSES.contains(c)),
        Some(_) => Some(glued),
    }
}

// --------------------------------------------------------------- reasoning

/// What a piece of streamed answer text turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    Reasoning(String),
    /// All [`Part::Text`] given since the last reasoning (or since the start)
    /// was reasoning: it was closed without having been opened, as with
    /// DeepSeek-R1, whose template writes `<think>` into the prompt. It is
    /// exactly the end of the answer so far: take it back from there and from
    /// the screen, and treat it as reasoning.
    WasReasoning(String),
}

const THINK_TAGS: [&str; 5] = ["think", "thinking", "thought", "reasoning", "reason"];
/// Prefixes some templates put before the name (`<mm:think>`).
const TAG_PREFIXES: [&str; 3] = ["mm:", "antml:", "minimax:"];
/// Longest opening tag (attributes can hold a signature).
const TAG_MAX: usize = 4_096;
/// Gemma's reasoning channel.
const GEMMA_THINK: &str = "<|channel>thought";
const GEMMA_THINK_END: &str = "<channel|>";

enum Tag {
    Open(usize),
    Close(usize),
    /// `<think/>`
    Empty(usize),
    /// The text ends in the middle of what may be one.
    Cut,
    No,
}

/// The reasoning tag at the start of `s`, which begins with `<`.
fn think_tag(s: &str) -> Tag {
    let b = s.as_bytes();
    let close = b.get(1) == Some(&b'/');
    let from = if close { 2 } else { 1 };
    let mut i = from + b[from.min(b.len())..].iter().take_while(|c| c.is_ascii_alphabetic() || **c == b':').count();
    let name = s[from.min(s.len())..i.min(s.len())].to_ascii_lowercase();
    let bare = TAG_PREFIXES.iter().find_map(|p| name.strip_prefix(p)).unwrap_or(&name);
    if i >= b.len() {
        let may = THINK_TAGS.iter().any(|t| t.starts_with(bare)) || TAG_PREFIXES.iter().any(|p| p.starts_with(name.as_str()));
        return if may { Tag::Cut } else { Tag::No };
    }
    if !THINK_TAGS.contains(&bare) {
        return Tag::No;
    }
    let blanks = |i: usize| b[i..].iter().take_while(|c| c.is_ascii_whitespace()).count();
    let cut = || if b.len() > TAG_MAX { Tag::No } else { Tag::Cut };
    if close {
        i += blanks(i);
        return match b.get(i) {
            None => cut(),
            Some(b'>') => Tag::Close(i + 1),
            _ => Tag::No,
        };
    }
    if !(b[i] == b'>' || b[i] == b'/' || b[i].is_ascii_whitespace()) {
        return Tag::No;
    }
    // Attributes, each with a value: "<think about it" is no tag.
    loop {
        i += blanks(i);
        match b.get(i) {
            None => return cut(),
            Some(b'>') => return Tag::Open(i + 1),
            Some(b'/') => {
                return match b.get(i + 1) {
                    None => cut(),
                    Some(b'>') => Tag::Empty(i + 2),
                    _ => Tag::No,
                }
            }
            Some(c) if c.is_ascii_alphabetic() => {}
            _ => return Tag::No,
        }
        i += b[i..].iter().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':')).count();
        i += blanks(i);
        match b.get(i) {
            None => return cut(),
            Some(b'=') => i += 1,
            _ => return Tag::No,
        }
        i += blanks(i);
        match b.get(i) {
            None => return cut(),
            Some(q @ (b'"' | b'\'')) => match b[i + 1..].iter().position(|c| c == q) {
                Some(p) => i += p + 2,
                None => return cut(),
            },
            Some(_) => i += b[i..].iter().take_while(|c| !c.is_ascii_whitespace() && **c != b'>').count(),
        }
    }
}

/// The beginning of a message in gpt-oss' format,
/// `<|start|>assistant<|channel|>analysis<|message|>`.
enum Head {
    Reasoning(usize),
    Answer(usize),
    /// A tool call: where its arguments begin, and the tool.
    Call(usize, String),
    Cut,
    No,
}

fn harmony_head(s: &str) -> Head {
    const START: &str = "<|start|>";
    const CHANNEL: &str = "<|channel|>";
    const MESSAGE: &str = "<|message|>";
    const MAX: usize = 240;
    // As far as the text goes, it has to look like one.
    let fits = |t: &str, word: &str| t.starts_with(word) || word.starts_with(t);
    let t = match s.strip_prefix(START) {
        Some(r) if fits(r, "assistant") => r.strip_prefix("assistant").unwrap_or(""),
        Some(_) => return Head::No,
        None if fits(s, CHANNEL) => s,
        None => return if START.starts_with(s) { Head::Cut } else { Head::No },
    };
    let t = t.trim_start();
    if !(fits(t, "to=") || fits(t, CHANNEL) || fits(t, MESSAGE)) {
        return Head::No;
    }
    if let Some(p) = t.find(CHANNEL) {
        if !["analysis", "commentary", "final"].iter().any(|c| fits(&t[p + CHANNEL.len()..], c)) {
            return Head::No;
        }
    }
    let Some(end) = s.find(MESSAGE).filter(|e| *e <= MAX && !s[..*e].contains('\n')) else {
        return if s.len() <= MAX && !s.contains('\n') { Head::Cut } else { Head::No };
    };
    let (head, n) = (&s[..end], end + MESSAGE.len());
    let to = head.split_once("to=").and_then(|(_, r)| r.split(|c: char| c.is_whitespace() || c == '<').next()).filter(|r| !matches!(*r, "" | "assistant" | "user" | "all"));
    match to {
        Some(tool) => Head::Call(n, tool.to_string()),
        None if head.split_once(CHANNEL).is_some_and(|(_, c)| c.starts_with("analysis")) => Head::Reasoning(n),
        None => Head::Answer(n),
    }
}

/// What ends a block of reasoning.
#[derive(Debug, Clone, Copy)]
enum End {
    /// `</think>`, by whatever of its names.
    Tag,
    /// The end of a gpt-oss message, or the next one.
    Message,
    /// Gemma's `<channel|>`.
    Channel,
}

enum Stop {
    Here(usize),
    Cut,
    No,
}

impl End {
    fn at(self, s: &str) -> Stop {
        let marks: &[(&str, bool)] = match self {
            End::Tag => {
                return match think_tag(s) {
                    Tag::Close(n) => Stop::Here(n),
                    Tag::Cut if s.len() == 1 || s.starts_with("</") => Stop::Cut,
                    _ => Stop::No,
                }
            }
            End::Message => &[("<|end|>", true), ("<|return|>", true), ("<|call|>", true), ("<|start|>", false), ("<|channel|>", false)],
            End::Channel => &[(GEMMA_THINK_END, true)],
        };
        match marks.iter().find(|(m, _)| s.starts_with(m)) {
            // The next message's own mark stays for it.
            Some((m, belongs)) => Stop::Here(if *belongs { m.len() } else { 0 }),
            None if marks.iter().any(|(m, _)| m.starts_with(s)) => Stop::Cut,
            None => Stop::No,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Stage {
    /// Nothing but blanks came so far.
    #[default]
    Start,
    /// Reasoning just ended.
    Between,
    Answer,
}

enum Step {
    /// Cannot be told yet.
    Wait,
    Text(usize),
    /// Markup that only has to go.
    Drop(usize),
    Open(usize, End),
    /// The answer so far was reasoning.
    Was(usize),
}

/// Splits reasoning written as `<think>…</think>` out of streamed answer text.
///
/// A tag counts at the start of the answer, after other reasoning, or alone on
/// its line outside of code blocks; everywhere else it is text. Nothing but
/// the tags is lost: blanks around them go with the reasoning, so the answer
/// begins with its first word.
#[derive(Debug, Default)]
pub struct ThinkFilter {
    /// Cannot be judged yet: what may become a tag, and blanks at the start.
    held: String,
    inside: Option<End>,
    stage: Stage,
    /// The answer since the last reasoning, in case it was reasoning too.
    said: String,
    lines: Lines,
    /// Opening tags the answer mentions: their closing ones are mentions too.
    mentioned: u32,
    /// gpt-oss' message marks have been seen: they are structure from now on.
    harmony: bool,
}

fn add(out: &mut Vec<Part>, reasoning: bool, text: &str) {
    if text.is_empty() {
        return;
    }
    match (out.last_mut(), reasoning) {
        (Some(Part::Text(t)), false) | (Some(Part::Reasoning(t)), true) => t.push_str(text),
        (_, true) => out.push(Part::Reasoning(text.to_string())),
        (_, false) => out.push(Part::Text(text.to_string())),
    }
}

impl ThinkFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The next piece of the answer; returns what is clear by now.
    pub fn push(&mut self, delta: &str) -> Vec<Part> {
        self.held.push_str(delta);
        self.run(false)
    }

    /// The end of the answer: what was held back is what it looks like.
    pub fn finish(&mut self) -> Vec<Part> {
        self.run(true)
    }

    /// The text so far ends inside of reasoning.
    pub fn in_reasoning(&self) -> bool {
        self.inside.is_some()
    }

    fn run(&mut self, last: bool) -> Vec<Part> {
        let text = std::mem::take(&mut self.held);
        let mut rest = text.as_str();
        let mut out = Vec::new();
        while !rest.is_empty() {
            let done = match self.inside {
                Some(end) => self.think(rest, end, last, &mut out),
                None => self.answer(rest, last, &mut out),
            };
            match done {
                Some(n) => rest = &rest[n..],
                None => break,
            }
        }
        self.held = rest.to_string();
        out
    }

    /// Reasoning up to what ends it. Returns how much of `s` is settled,
    /// `None` when all of it has to wait.
    fn think(&mut self, s: &str, end: End, last: bool, out: &mut Vec<Part>) -> Option<usize> {
        let mut from = 0;
        while let Some(p) = s[from..].find('<').map(|p| from + p) {
            match end.at(&s[p..]) {
                Stop::Here(n) => {
                    add(out, true, &s[..p]);
                    self.inside = None;
                    self.start_over();
                    return Some(p + n);
                }
                Stop::Cut if !last => {
                    add(out, true, &s[..p]);
                    return Some(p).filter(|p| *p > 0);
                }
                _ => from = p + 1,
            }
        }
        add(out, true, s);
        Some(s.len())
    }

    /// The answer up to the next tag that counts.
    fn answer(&mut self, s: &str, last: bool, out: &mut Vec<Part>) -> Option<usize> {
        let blanks = if self.stage == Stage::Answer { 0 } else { s.len() - s.trim_start().len() };
        if blanks > 0 && self.stage == Stage::Between {
            add(out, true, &s[..blanks]);
            return Some(blanks);
        }
        if blanks == s.len() && !last {
            return None;
        }
        // Four blanks make what follows code.
        if s[..blanks].rsplit('\n').next().is_some_and(|l| l.len() > 3 || l.contains('\t')) {
            self.say(out, &s[..blanks]);
            return Some(blanks);
        }
        let p = match s.find('<') {
            Some(p) if p == blanks => p,
            p => {
                let n = p.unwrap_or(s.len());
                self.say(out, &s[..n]);
                return Some(n);
            }
        };
        match self.judge(&s[p..], last) {
            Step::Wait => None,
            Step::Text(n) => {
                self.say(out, &s[..p + n]);
                Some(p + n)
            }
            Step::Drop(n) => {
                add(out, true, &s[..p]);
                self.start_over();
                Some(p + n)
            }
            Step::Open(n, end) => {
                add(out, true, &s[..p]);
                self.start_over();
                self.inside = Some(end);
                Some(p + n)
            }
            Step::Was(n) => {
                out.push(Part::WasReasoning(std::mem::take(&mut self.said)));
                self.start_over();
                Some(p + n)
            }
        }
    }

    fn say(&mut self, out: &mut Vec<Part>, text: &str) {
        add(out, false, text);
        self.said.push_str(text);
        self.lines.push(text);
        self.stage = Stage::Answer;
    }

    fn start_over(&mut self) {
        self.stage = Stage::Between;
        self.said.clear();
        self.lines = Lines::default();
        self.mentioned = 0;
    }

    /// What the `<` at the start of `t` begins.
    fn judge(&mut self, t: &str, last: bool) -> Step {
        let early = self.stage != Stage::Answer;
        if t.starts_with("<|") {
            if self.harmony {
                for mark in ["<|end|>", "<|return|>"] {
                    if t.starts_with(mark) {
                        return Step::Drop(mark.len());
                    }
                    if !last && mark.starts_with(t) {
                        return Step::Wait;
                    }
                }
            }
            if early || self.harmony {
                let head = harmony_head(t);
                self.harmony |= !matches!(head, Head::Cut | Head::No);
                match head {
                    Head::Reasoning(n) => return Step::Open(n, End::Message),
                    Head::Answer(n) => return Step::Drop(n),
                    // Left for call_blocks.
                    Head::Call(n, _) => return Step::Text(n),
                    Head::Cut if !last => return Step::Wait,
                    _ => {}
                }
            }
            if early && t.starts_with(GEMMA_THINK) {
                return Step::Open(GEMMA_THINK.len(), End::Channel);
            }
            return if early && !last && GEMMA_THINK.starts_with(t) { Step::Wait } else { Step::Text(1) };
        }
        let code = self.lines.in_fence();
        match think_tag(t) {
            Tag::No => Step::Text(1),
            Tag::Cut if last || (code && !(self.harmony && t == "<")) => Step::Text(1),
            Tag::Cut => Step::Wait,
            Tag::Open(n) if early => Step::Open(n, End::Tag),
            Tag::Close(n) | Tag::Empty(n) if early => Step::Drop(n),
            Tag::Open(n) | Tag::Close(n) | Tag::Empty(n) if code || self.lines.in_span() => Step::Text(n),
            Tag::Close(n) if self.mentioned > 0 => {
                self.mentioned -= 1;
                Step::Text(n)
            }
            Tag::Close(n) => match is_meant(&self.said, &t[n..], last) {
                None => Step::Wait,
                Some(true) => Step::Was(n),
                Some(false) => Step::Text(n),
            },
            tag @ (Tag::Open(n) | Tag::Empty(n)) => {
                let opens = matches!(tag, Tag::Open(_));
                if self.lines.fresh() {
                    let next = t[n..].trim_start_matches([' ', '\t', '\r']);
                    if next.is_empty() && !last {
                        return Step::Wait;
                    }
                    if next.is_empty() || next.starts_with('\n') {
                        return if opens { Step::Open(n, End::Tag) } else { Step::Drop(n) };
                    }
                }
                if opens {
                    self.mentioned += 1;
                }
                Step::Text(n)
            }
        }
    }
}

// --------------------------------------------------------------- tool calls

/// Tool calls a model wrote as text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// The answer without them.
    pub text: String,
    /// Tool name and arguments of each. The arguments are JSON text as it
    /// comes from a provider, possibly damaged or cut off: give them to
    /// [`crate::tools::repair::prepare`]. Formats without types (`<parameter=x>5</parameter>`)
    /// have strings for values.
    pub calls: Vec<(String, String)>,
    /// What was taken out, as it was written.
    pub markup: Vec<String>,
}

/// `s` without blanks and without backslashes, which stand in front of quotes
/// in JSON and in the tags [`crate::tools::untrusted`] took the effect from.
fn dense(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && *c != '\\').collect()
}

/// What a model has read, to tell a call it only repeats from one it makes:
/// a call that stands in a file, a web page or the user's words as well was
/// written by somebody else, and nobody asked for it.
pub struct Read {
    dense: Vec<String>,
    lines: Vec<Vec<String>>,
}

impl Read {
    pub fn new(text: &str) -> Self {
        // `12| ` in front of every line of a file.
        static NUMBERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[^\w\n]{0,6}\d+\| ?").unwrap());
        static CODES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\u([0-9a-fA-F]{4})").unwrap());
        let mut forms = vec![text.to_string()];
        if text.contains("\\n") || text.contains("\\u") || text.contains("&lt;") {
            // As it reads once JSON or HTML around it is taken off.
            let t = CODES.replace_all(text, |c: &regex::Captures| u32::from_str_radix(&c[1], 16).ok().and_then(char::from_u32).unwrap_or(' ').to_string());
            forms.push([("\\r", " "), ("\\n", "\n"), ("\\t", " "), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#34;", "\""), ("&#39;", "'"), ("&amp;", "&")].iter().fold(t.into_owned(), |t, (code, is)| t.replace(code, is)));
        }
        Self {
            dense: forms.iter().flat_map(|t| [dense(t), dense(&NUMBERS.replace_all(t, ""))]).collect(),
            lines: forms.iter().map(|t| t.lines().map(dense).filter(|l| !l.is_empty()).collect()).collect(),
        }
    }

    /// `markup` stands in there, whatever is in front of its lines (numbers, the
    /// name of the file, `+`) and however they are broken or escaped.
    pub fn holds(&self, markup: &str) -> bool {
        let want = dense(markup);
        let rows: Vec<String> = markup.lines().map(dense).filter(|l| !l.is_empty()).collect();
        !want.is_empty() && (self.dense.iter().any(|d| d.contains(&want)) || (rows.len() > 1 && self.lines.iter().any(|l| in_rows(l, &rows))))
    }
}

/// `rows` stand one below the other in `lines`. The first may have any words
/// in front of it, the last any behind it; the others only what every line
/// has: `ls` is not `cd /tmp && ls`.
fn in_rows(lines: &[String], rows: &[String]) -> bool {
    /// Lines of something else in between: a page ends, a diff takes one out.
    const GAP: usize = 2;
    let words = |s: &str| s.chars().filter(|c| c.is_alphabetic()).collect::<String>();
    let (first, others) = (&rows[0], &rows[1..]);
    (0..lines.len()).filter(|i| lines[*i].ends_with(first.as_str())).any(|from| {
        let (mut at, mut front) = (from + 1, None);
        others.iter().enumerate().all(|(k, row)| {
            let last = k + 1 == others.len();
            let hit = lines[at.min(lines.len())..].iter().take(GAP + 1).position(|l| {
                let before = if last { l.find(row.as_str()).map(|p| &l[..p]) } else { l.strip_suffix(row.as_str()) };
                before.is_some_and(|b| *front.get_or_insert_with(|| words(b)) == words(b))
            });
            at += hit.map_or(0, |n| n + 1);
            hit.is_some()
        })
    })
}

/// More calls in one answer are no plan but an accident.
const MAX_CALLS: usize = 64;

/// The tool and its arguments; `None`: the call has none.
type Call = (String, Option<String>);

/// `functions.read_file:0` → `read_file`.
fn bare_name(raw: &str) -> &str {
    let n = raw.trim().trim_matches(['"', '\'', '`']);
    let n = n.strip_prefix("functions.").or_else(|| n.strip_prefix("functions/")).unwrap_or(n);
    n.rsplit_once(':').filter(|(_, i)| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit())).map_or(n, |(n, _)| n)
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/')
}

fn is_name(n: &str) -> bool {
    (1..=100).contains(&n.len()) && n.chars().all(name_char)
}

/// A template token at the start of `s`, as `tool_call_begin` for
/// `<|tool_call_begin|>` or `<｜tool▁call▁begin｜>`, and its length. Some
/// servers spell it with `_` for `▁` or lose one of the bars.
fn token(s: &str) -> Option<(String, usize)> {
    let t = s.strip_prefix('<')?;
    let end = t.char_indices().take(48).find(|(_, c)| *c == '>')?.0;
    let word = t[..end].trim_matches(['|', '｜']);
    if word.is_empty() || word.len() == end {
        return None;
    }
    let key: String = word.chars().map(|c| if c == '▁' { '_' } else { c.to_ascii_lowercase() }).collect();
    key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '/').then_some((key, end + 2))
}

/// The next token with one of these names: where it begins and ends.
fn find_token(t: &str, from: usize, keys: &[&str]) -> Option<(usize, usize, String)> {
    t[from..].match_indices('<').find_map(|(p, _)| token(&t[from + p..]).filter(|(k, _)| keys.contains(&k.as_str())).map(|(k, n)| (from + p, from + p + n, k)))
}

/// After blanks and, when it is there, a token with one of these names.
fn skip_token(t: &str, at: usize, keys: &[&str]) -> usize {
    let from = skip_blanks(t, at);
    token(&t[from..]).filter(|(k, _)| keys.contains(&k.as_str())).map_or(at, |(_, n)| from + n)
}

/// Where the JSON object or list at `t[i..]` ends. `Err`: the text ends first;
/// with the brackets that are missing, or `None` inside a string.
fn json_end(t: &str, i: usize) -> Result<usize, Option<String>> {
    let b = t.as_bytes();
    if !matches!(b.get(i), Some(b'{' | b'[')) {
        return Err(None);
    }
    let (mut open, mut quoted, mut j) = (Vec::new(), false, i);
    while j < b.len() {
        match b[j] {
            b'\\' if quoted => j += 1,
            b'"' => quoted = !quoted,
            b'{' if !quoted => open.push('}'),
            b'[' if !quoted => open.push(']'),
            b'}' | b']' if !quoted => {
                open.pop();
                if open.is_empty() {
                    return Ok(j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
    Err((!quoted).then(|| open.iter().rev().collect()))
}

/// JSON with the brackets a weak model forgot at its end.
fn closed(raw: &str) -> String {
    let raw = raw.trim_end();
    format!("{raw}{}", json_end(raw, 0).err().flatten().unwrap_or_default())
}

/// The JSON arguments at `t[i..]`, and where they end: at their last bracket,
/// else at the mark `end` finds, else they are cut off like the reply.
fn json_args(t: &str, i: usize, end: &dyn Fn() -> Option<usize>) -> (String, usize) {
    match json_end(t, i) {
        Ok(e) => (t[i..e].to_string(), e),
        Err(_) => match end() {
            Some(e) => (closed(&t[i..e]), e),
            None => (t[i..].to_string(), t.len()),
        },
    }
}

/// Keys that name the tool, and that hold its arguments.
const NAME_KEYS: [&str; 4] = ["name", "tool", "tool_name", "function"];
const ARG_KEYS: [&str; 5] = ["arguments", "parameters", "args", "params", "input"];

fn read_call(v: &Value) -> Option<Call> {
    // {"type": "function", "function": {"name": …, "arguments": "{…}"}}
    let v = v.get("function").filter(|f| f.is_object()).unwrap_or(v);
    let name = NAME_KEYS.iter().find_map(|k| v.get(k).and_then(Value::as_str))?;
    let args = match ARG_KEYS.iter().find_map(|k| v.get(k)) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(o @ Value::Object(_)) => Some(o.to_string()),
        Some(_) => return None,
    };
    is_name(bare_name(name)).then(|| (name.to_string(), args))
}

/// Calls in JSON: `{"name": …, "arguments": {…}}` or a list of them.
fn read_calls(raw: &str) -> Vec<Call> {
    let v = match parse_args(raw) {
        Parsed::Good(v) | Parsed::Mended(v) => v,
        _ => return Vec::new(),
    };
    let list = match v.get("tool_calls").filter(|l| l.is_array()).unwrap_or(&v) {
        Value::Array(a) => a.iter().map(read_call).collect::<Option<Vec<_>>>(),
        one => read_call(one).map(|c| vec![c]),
    };
    list.unwrap_or_default()
}

/// Name and arguments of a call in damaged or cut off JSON, as they stand: the
/// model is told what is wrong with them.
fn loose_call(raw: &str, whole: bool) -> Option<Call> {
    static NAME: OnceLock<Regex> = OnceLock::new();
    static ARGS: OnceLock<Regex> = OnceLock::new();
    let name = NAME.get_or_init(|| Regex::new(r#""(?:name|tool|tool_name|function)"\s*:\s*"([^"\\]{1,100})""#).unwrap()).captures(raw)?[1].to_string();
    let args = match ARGS.get_or_init(|| Regex::new(r#""(?:arguments|parameters|args|params|input)"\s*:\s*"#).unwrap()).find(raw) {
        Some(m) => {
            let rest = raw[m.end()..].trim_end();
            let rest = if whole { rest.strip_suffix('}').unwrap_or(rest) } else { rest };
            Some(if rest.is_empty() { "{".to_string() } else { rest.to_string() })
        }
        None if whole => None,
        None => Some("{".to_string()),
    };
    is_name(bare_name(&name)).then_some((name, args))
}

/// One or more JSON calls from `t[i..]` on, with blanks, `,` or `;` between
/// them, and where they end. `close` is the tag that follows them.
fn json_calls(t: &str, i: usize, close: &str) -> Option<(Vec<Call>, usize)> {
    let mut calls: Vec<Call> = Vec::new();
    let (mut at, mut end) = (i, i);
    while calls.len() < MAX_CALLS {
        let from = t.len() - t[at..].trim_start_matches(|c: char| c.is_whitespace() || (!calls.is_empty() && matches!(c, ',' | ';'))).len();
        if !t[from..].starts_with(['{', '[']) {
            break;
        }
        let (raw, next, whole) = match json_end(t, from) {
            Ok(e) => (t[from..e].to_string(), e, true),
            Err(_) => match t[from..].find(close).filter(|_| !close.is_empty()) {
                Some(p) => (closed(&t[from..from + p]), from + p, true),
                None => (t[from..].to_string(), t.len(), false),
            },
        };
        let mut found = if whole { read_calls(&raw) } else { Vec::new() };
        if found.is_empty() {
            found.extend(loose_call(&raw, whole));
        }
        if found.is_empty() {
            break;
        }
        calls.append(&mut found);
        (at, end) = (next, next);
    }
    (!calls.is_empty()).then_some((calls, end))
}

fn without_break(v: &str, at_start: bool) -> Option<&str> {
    if at_start { v.strip_prefix("\r\n").or_else(|| v.strip_prefix('\n')) } else { v.strip_suffix("\r\n").or_else(|| v.strip_suffix('\n')) }
}

/// Text between two tags without the line break at either end: Qwen3-Coder
/// writes every value on lines of its own.
fn unwrapped(v: &str) -> &str {
    let v = without_break(v, true).unwrap_or(v);
    without_break(v, false).unwrap_or(v)
}

/// The same where values stand right between the tags, and only some models
/// wrap them: one break alone belongs to the value (a file's last line end).
fn unwrapped_if_both(v: &str) -> &str {
    without_break(v, true).and_then(|v| without_break(v, false)).unwrap_or(v)
}

/// A value exactly as it stands.
fn as_is(v: &str) -> &str {
    v
}

/// Where the raw value at `t[i..]` ends and where the text goes on. A closing
/// tag inside of it (a file about XML) is not followed by the next argument or
/// the end of the call. `None`: the reply ended in the value.
fn value_end(t: &str, i: usize, close: &str, next: &[&str]) -> Option<(usize, usize)> {
    let mut first = None;
    for (p, _) in t[i..].match_indices(close) {
        let hit = (i + p, i + p + close.len());
        let s = t[hit.1..].trim_start();
        if s.is_empty() || next.iter().any(|n| s.starts_with(n)) {
            return Some(hit);
        }
        first = first.or(Some(hit));
    }
    // The closing tag was forgotten.
    first.or_else(|| next.iter().filter_map(|n| t[i..].find(n)).min().map(|p| (i + p, i + p)))
}

/// Arguments from `t[i..]` on, as JSON text, and where they end. `key` reads
/// the tag one begins with: its name, the tag's length, and whether the value
/// is JSON; `value_of` takes the text between the tags for the value. Arguments
/// the reply was cut off in stay open, so they are not run.
fn arguments(t: &str, i: usize, key: &dyn Fn(&str) -> Option<(String, usize, bool)>, value_of: fn(&str) -> &str, close: &str, next: &[&str]) -> (String, usize) {
    let mut map = Map::new();
    let open = |map: Map<String, Value>, name: &str, part: &str| {
        let mut s = Value::Object(map).to_string();
        s.pop();
        let value = json!(part).to_string();
        format!("{s}{}{}:{}", if s.len() > 1 { "," } else { "" }, json!(name), &value[..value.len() - 1])
    };
    let mut at = i;
    loop {
        let from = skip_blanks(t, at);
        let Some((name, n, is_json)) = key(&t[from..]) else {
            let rest = &t[from..];
            let cut = rest.starts_with('<') && !rest.contains('>') && !next.iter().any(|n| n.starts_with("</") && n.starts_with(rest));
            return if cut { (open(map, "?", ""), t.len()) } else { (Value::Object(map).to_string(), at) };
        };
        let Some((stop, after)) = value_end(t, from + n, close, next) else {
            return (open(map, &name, value_of(&t[from + n..])), t.len());
        };
        let text = value_of(&t[from + n..stop]);
        let value = if is_json { serde_json::from_str(text.trim()).unwrap_or_else(|_| json!(text)) } else { json!(text) };
        map.insert(name, value);
        at = after;
    }
}

/// The end of a call in tags. Without arguments it needs its end tag: the
/// opening one alone may just be mentioned, or the reply was cut off there.
fn tags_end(t: &str, name: &str, args: String, at: usize, end: &str) -> Option<(Call, usize)> {
    let from = skip_blanks(t, at);
    let rest = &t[from..];
    if rest.starts_with(end) || (rest.len() > 1 && end.starts_with(rest)) {
        let n = rest.find('>').map_or(rest.len(), |p| p + 1);
        return Some(((name.to_string(), Some(args)), from + n));
    }
    match args == "{}" {
        true if from < t.len() => None,
        true => Some(((name.to_string(), Some("{".to_string())), t.len())),
        false => Some(((name.to_string(), Some(args)), at)),
    }
}

/// Qwen3-Coder: `<function=name><parameter=x>…</parameter></function>`. Llama
/// 3.1 writes the arguments as JSON in between.
fn function(t: &str, i: usize) -> Option<(Call, usize)> {
    const OPEN: &str = "<function=";
    let r = &t[i + OPEN.len()..];
    let n = r.find('>')?;
    let name = r[..n].trim().trim_matches(['"', '\'']);
    if !is_name(bare_name(name)) {
        return None;
    }
    let body = i + OPEN.len() + n + 1;
    let from = skip_blanks(t, body);
    let (args, at) = if t[from..].starts_with('{') {
        json_args(t, from, &|| t[from..].find("</function").map(|p| from + p))
    } else {
        let key = |s: &str| {
            let r = s.strip_prefix("<parameter=")?;
            let n = r.find('>')?;
            Some((r[..n].trim().trim_matches(['"', '\'']).to_string(), "<parameter=".len() + n + 1, false))
        };
        arguments(t, body, &key, unwrapped, "</parameter>", &["<parameter=", "</function", "</tool_call>", "<tool_call>"])
    };
    tags_end(t, name, args, at, "</function")
}

/// The value of an attribute in an opening tag.
fn attribute(tag: &str, key: &str) -> Option<String> {
    tag.match_indices(key).find_map(|(p, _)| {
        let free = tag[..p].chars().next_back().is_none_or(char::is_whitespace);
        let v = tag[p + key.len()..].trim_start().strip_prefix('=').filter(|_| free)?.trim_start();
        let q = v.chars().next().filter(|q| matches!(q, '"' | '\''))?;
        v[1..].split(q).next().map(str::to_string)
    })
}

/// What stands between `<` and the name in the `<invoke>` family. DeepSeek's
/// mark has a blank behind it since V4.1 and none before; servers that put the
/// tokens together their own way add blanks around the bars or double them. The
/// first one that fits is taken, so the forms with a blank come first.
const INVOKE_PREFIXES: [&str; 13] =
    ["", "｜DSML｜ ", "|DSML| ", "｜DSML｜", "|DSML|", " ｜ DSML ｜ ", " | DSML | ", "｜｜DSML｜｜ ", "||DSML|| ", "｜｜DSML｜｜", "||DSML||", "antml:", "minimax:"];

/// Reads the tag an argument of the `<invoke>` family begins with.
fn parameter(s: &str, open: &str) -> Option<(String, usize, bool)> {
    let r = s.strip_prefix(open)?;
    let n = r.find('>')?;
    Some((attribute(&r[..n], "name")?, open.len() + n + 1, attribute(&r[..n], "string").as_deref() == Some("false")))
}

/// Anthropic's `<invoke name="…"><parameter name="…">…</parameter></invoke>`.
/// MiniMax writes the same, DeepSeek since V3.2 with its mark in every tag:
/// `<｜DSML｜invoke name="…">`, from V4.1 on `<｜DSML｜ invoke name="…">`.
fn invoke(t: &str, i: usize) -> Option<(Call, usize)> {
    let prefix = INVOKE_PREFIXES.iter().find(|p| t[i..].starts_with(&format!("<{p}invoke ")))?;
    let body = i + t[i..].find('>')? + 1;
    let name = attribute(&t[i..body], "name").filter(|n| is_name(bare_name(n)))?;
    let (open, close, end) = (format!("<{prefix}parameter "), format!("</{prefix}parameter>"), format!("</{prefix}invoke>"));
    let deepseek = prefix.contains("DSML");
    let (args, at) = arguments(t, body, &|s| parameter(s, &open), if deepseek { as_is } else { unwrapped_if_both }, &close, &[&open, &end]);
    // An end tag too many, or one in another spelling, is no part of the value.
    let args = match clean_arguments(&args, &|_| true) {
        Some(clean) if deepseek => clean,
        None if deepseek && serde_json::from_str::<Value>(&args).is_ok() => return None,
        _ => args,
    };
    tags_end(t, &name, args, at, &end)
}

/// GLM, after its `<tool_call>`: `name\n<arg_key>k</arg_key>\n<arg_value>v</arg_value>`.
fn glm(t: &str, i: usize) -> Option<(Call, usize)> {
    const END: &str = "</tool_call>";
    let n = t[i..].find(|c| !name_char(c)).unwrap_or(t.len() - i);
    let name = t[i..i + n].trim_end_matches(':');
    if !is_name(bare_name(name)) {
        return None;
    }
    let from = skip_blanks(t, i + n);
    let (args, at) = if t[from..].starts_with('{') {
        json_args(t, from, &|| t[from..].find(END).map(|p| from + p))
    } else {
        let key = |s: &str| {
            let r = s.strip_prefix("<arg_key>")?;
            let (name, rest) = r.split_once("</arg_key>")?;
            let value = rest.trim_start().strip_prefix("<arg_value>")?;
            Some((name.trim().to_string(), s.len() - value.len(), false))
        };
        arguments(t, from, &key, as_is, "</arg_value>", &["<arg_key>", END])
    };
    tags_end(t, name, args, at, END)
}

/// Kimi, after `<|tool_call_begin|>`: `functions.name:0<|tool_call_argument_begin|>{…}`,
/// and DeepSeek: `name<｜tool▁sep｜>{…}`, before V3.1 `function<｜tool▁sep｜>name`
/// and the arguments in a code fence.
fn with_tokens(t: &str, i: usize) -> Option<(Call, usize)> {
    const END: [&str; 4] = ["tool_call_end", "tool_calls_end", "tool_calls_section_end", "tool_call_begin"];
    let (sep, mut at, key) = find_token(t, i, &["tool_call_argument_begin", "tool_sep"]).filter(|(p, ..)| p - i <= 200)?;
    let mut name = t[i..sep].trim();
    if key == "tool_sep" && name == "function" {
        let n = t[at..].find(['\n', '`', '{', '<']).unwrap_or(t.len() - at);
        name = t[at..at + n].trim();
        at += n;
    }
    if !is_name(bare_name(name)) {
        return None;
    }
    at = skip_blanks(t, at);
    let fenced = t[at..].starts_with("```");
    if fenced {
        at = skip_blanks(t, at + t[at..].find('\n').unwrap_or(t.len() - at));
    }
    let end = || find_token(t, at, &END).map(|(p, ..)| p);
    let (args, mut after) = if t[at..].starts_with('{') {
        json_args(t, at, &end)
    } else if end() == Some(at) {
        ("{}".to_string(), at)
    } else if at == t.len() {
        ("{".to_string(), at)
    } else {
        return None;
    };
    if fenced {
        let from = skip_blanks(t, after);
        after = if t[from..].starts_with("```") { from + 3 } else { after };
    }
    Some(((name.to_string(), Some(args)), skip_token(t, after, &["tool_call_end"])))
}

/// Mistral, after `[TOOL_CALLS]`: `[{"name": …}]` or `name{…}`, also as
/// `name[CALL_ID]…[ARGS]{…}`.
fn mistral(t: &str, i: usize) -> Option<(Vec<Call>, usize)> {
    let from = skip_blanks(t, i);
    if t[from..].starts_with(['{', '[']) {
        return json_calls(t, from, "");
    }
    let n = t[from..].find(|c| !name_char(c)).unwrap_or(t.len() - from);
    let name = t[from..from + n].to_string();
    if !is_name(bare_name(&name)) {
        return None;
    }
    let mut at = from + n;
    if let Some(r) = t[at..].strip_prefix("[CALL_ID]") {
        at = t.len() - r.len() + r.find(['[', '{']).unwrap_or(r.len());
    }
    at = skip_blanks(t, t[at..].strip_prefix("[ARGS]").map_or(at, |r| t.len() - r.len()));
    if at == t.len() {
        return Some((vec![(name, Some("{".to_string()))], at));
    }
    let (args, end) = t[at..].starts_with('{').then(|| json_args(t, at, &|| None))?;
    Some((vec![(name, Some(args))], end))
}

/// Gemma, after `<|tool_call>`: `call:name{path:<|"|>a.txt<|"|>,n:2}`.
fn gemma(t: &str, i: usize) -> Option<(Call, usize)> {
    const QUOTE: &str = "<|\"|>";
    let r = t[i..].strip_prefix("call:")?;
    let n = r.find('{')?;
    let name = r[..n].trim();
    if !is_name(bare_name(name)) {
        return None;
    }
    let (mut args, mut depth, mut at) = (String::new(), 0i32, t.len() - r.len() + n);
    while let Some(c) = t[at..].chars().next() {
        if let Some(s) = t[at..].strip_prefix(QUOTE) {
            let Some(n) = s.find(QUOTE) else {
                args.push_str(json!(s).to_string().trim_end_matches('"'));
                return Some(((name.to_string(), Some(args)), t.len()));
            };
            args.push_str(&json!(s[..n]).to_string());
            at += n + 2 * QUOTE.len();
            continue;
        }
        depth += match c {
            '{' | '[' => 1,
            '}' | ']' => -1,
            _ => 0,
        };
        args.push(c);
        at += c.len_utf8();
        if depth == 0 {
            break;
        }
    }
    // Bare keys and values: valid for `parse_args`, not for JSON.
    if let Parsed::Good(v) | Parsed::Mended(v) = parse_args(&args) {
        args = v.to_string();
    }
    Some(((name.to_string(), Some(args)), at))
}

/// The call (Mistral and JSON lists: calls) at `t[i..]`, and where it ends.
fn call_at(t: &str, i: usize) -> Option<(Vec<Call>, usize)> {
    const TAG_END: &str = "</tool_call>";
    let one = |c: Option<(Call, usize)>| c.map(|(c, end)| (vec![c], end));
    let s = &t[i..];
    if s.starts_with("<tool_call>") {
        let from = skip_blanks(t, i + "<tool_call>".len());
        let (calls, end) = match t.as_bytes().get(from)? {
            b'{' | b'[' => json_calls(t, from, TAG_END),
            b'<' if t[from..].starts_with("<function=") => one(function(t, from)),
            _ => one(glm(t, from)),
        }?;
        // The end tag, after a bracket too many.
        let rest = t[end..].trim_start_matches(|c: char| c.is_whitespace() || c == '}');
        return Some((calls, if rest.starts_with(TAG_END) { t.len() - rest.len() + TAG_END.len() } else { end }));
    }
    if s.starts_with("<function=") {
        return one(function(t, i));
    }
    if s.starts_with("[TOOL_CALLS]") {
        return mistral(t, i + "[TOOL_CALLS]".len());
    }
    if let Some((key, n)) = token(s) {
        let from = skip_blanks(t, i + n);
        match key.as_str() {
            "tool_call_begin" => return one(with_tokens(t, i + n)),
            "python_tag" => return json_calls(t, from, ""),
            // Granite and Phi write a list, Gemma its own format.
            "tool_call" => {
                let (calls, end) = if t[from..].starts_with("call:") { one(gemma(t, from)) } else { json_calls(t, from, "") }?;
                let rest = t[end..].trim_start();
                let close = ["<tool_call|>", "<|/tool_call|>"].iter().find(|c| rest.starts_with(**c)).map(|c| t.len() - rest.len() + c.len());
                return Some((calls, close.unwrap_or(end)));
            }
            _ => {}
        }
    }
    if let Head::Call(n, name) = harmony_head(s) {
        let from = skip_blanks(t, i + n);
        let mark = || find_token(t, from, &["call", "end", "return"]).map(|(p, ..)| p);
        let (args, end) = if t[from..].starts_with('{') {
            json_args(t, from, &mark)
        } else if mark() == Some(from) {
            ("{}".to_string(), from)
        } else if from == t.len() {
            ("{".to_string(), from)
        } else {
            return None;
        };
        return Some((vec![(name, Some(args))], skip_token(t, end, &["call", "end"])));
    }
    one(invoke(t, i))
}

/// Length of a tag at the start of `s` that only wraps calls or ends one.
fn wrapper(s: &str) -> Option<usize> {
    if let Some((key, n)) = token(s) {
        return matches!(key.as_str(), "tool_calls_begin" | "tool_calls_end" | "tool_calls_section_begin" | "tool_calls_section_end" | "tool_call_end").then_some(n);
    }
    let (closes, t) = match s.strip_prefix("</") {
        Some(t) => (true, t),
        None => (false, s.strip_prefix('<')?),
    };
    let prefix = INVOKE_PREFIXES.iter().skip(1).find(|p| t.starts_with(**p)).copied().unwrap_or("");
    let t = &t[prefix.len()..];
    let mut names = vec!["tool_calls>", "function_calls>"];
    if closes || !prefix.is_empty() {
        names.push("tool_call>");
    }
    if closes {
        names.extend(["invoke>", "function>"]);
    }
    if prefix.contains("DSML") {
        // V4.1's name for the block, and an end tag too many.
        names.extend(["calls>"].into_iter().chain(closes.then_some("parameter>")));
    }
    names.iter().find(|n| t.starts_with(**n)).map(|n| s.len() - t.len() + n.len())
}

/// Calls that were read together: tool and arguments of each, the pieces of
/// markup they stand in, and where the last wrapper ends.
type Calls = (Vec<(String, String)>, Vec<(usize, usize)>, usize);

/// The calls of known tools that begin at `t[at..]` with what wraps them. No
/// calls: something else, or tools nobody knows.
fn block_at(t: &str, at: usize, known: &dyn Fn(&str) -> bool) -> Option<Calls> {
    let (mut calls, mut pieces) = (Vec::new(), Vec::new());
    let (mut i, mut end) = (at, at);
    while calls.len() < MAX_CALLS {
        let from = skip_blanks(t, i);
        if let Some(n) = wrapper(&t[from..]) {
            i = from + n;
            if !calls.is_empty() {
                end = i;
            }
            continue;
        }
        let Some((found, next)) = call_at(t, from) else { break };
        let mine: Vec<(String, String)> = found.into_iter().map(|(n, a)| (bare_name(&n).to_string(), a.unwrap_or_else(|| "{}".to_string()))).filter(|(n, _)| known(n)).collect();
        if mine.is_empty() {
            if calls.is_empty() {
                end = next;
            }
            break;
        }
        for c in mine {
            // Written twice, meant once.
            if calls.last() != Some(&c) {
                calls.push(c);
            }
        }
        pieces.push((from, next));
        (i, end) = (next, next);
    }
    (end > at).then_some((calls, pieces, end))
}

/// Languages of a code block that can be nothing but a call.
const CALL_FENCES: [&str; 6] = ["", "json", "tool_call", "tool_calls", "tool", "function_call"];

/// The inside of a text that is a single code block of such a language.
fn only_fence(body: &str) -> Option<&str> {
    let (lang, rest) = body.strip_prefix("```")?.split_once('\n')?;
    let inner = rest.trim_end().strip_suffix("```").unwrap_or(rest);
    let single = !inner.lines().any(|l| l.trim_start().starts_with("```"));
    (single && CALL_FENCES.contains(&lang.trim().to_ascii_lowercase().as_str())).then_some(inner)
}

/// Where an answer begins after `[mood: happy]` and other directions in
/// brackets (see [`crate::mood`]).
fn after_directions(text: &str) -> usize {
    let mut at = 0;
    loop {
        let from = skip_blanks(text, at);
        let Some(end) = text[from..].strip_prefix('[').and_then(|r| r.find(']')).filter(|e| (1..=48).contains(e)) else { return from };
        if !text[from + 1..=from + end].chars().all(|c| c.is_alphabetic() || " ,:;+/-".contains(c)) {
            return from;
        }
        at = from + end + 2;
    }
}

/// How a call that stands in a text is meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// It is made.
    Meant,
    /// It is shown: an example, a quotation, a part of a sentence.
    Shown,
    /// It may be either.
    Unclear,
}

/// What has to be known to tell the calls in a text.
pub struct Judge<'a> {
    /// A tool can be called by this name, however it is spelled (`Bash`).
    /// `true`: the call stands in DeepSeek's tags. Nothing else looks like
    /// those, so any name counts there and the model hears what is wrong with it.
    pub known: &'a dyn Fn(&str, bool) -> bool,
    /// There is a tool of exactly this name: plain JSON may be data.
    pub exact: &'a dyn Fn(&str) -> bool,
    /// The model calls through the interface: plain JSON from it may be what
    /// the user asked to see. Others have no other way to call.
    pub by_interface: bool,
    /// The model has read this markup somewhere (see [`Read`]).
    pub quoted: &'a dyn Fn(&str) -> bool,
}

/// Calls that stand together, with what wraps them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub from: usize,
    pub to: usize,
    /// Tool name and arguments of each, as in [`Found`].
    pub calls: Vec<(String, String)>,
    pub reading: Reading,
}

/// An answer that is nothing but a call in plain JSON or in a code block.
fn whole_answer(text: &str, j: &Judge) -> Option<Block> {
    let lead = after_directions(text);
    let body = text[lead..].trim();
    let inner = only_fence(body).map(str::trim);
    let t = inner.unwrap_or(body);
    let json = t.starts_with(['{', '[']) && !t.starts_with("[TOOL_CALLS]");
    let (calls, end) = if json {
        let (calls, end) = json_calls(t, 0, "")?;
        // Plain JSON needs arguments that can be read: there is no mark that says "call".
        let calls: Option<Vec<_>> = calls.into_iter().map(|(n, a)| Some((bare_name(&n).to_string(), a?))).collect();
        (calls.filter(|c| c.iter().all(|(n, a)| (j.exact)(n) && matches!(parse_args(a), Parsed::Good(Value::Object(_)) | Parsed::Mended(Value::Object(_)))))?, end)
    } else {
        let (calls, _, end) = block_at(inner?, 0, j.exact)?;
        (calls, end)
    };
    let all = t[end..].trim_matches(|c: char| c.is_whitespace() || c == ';').is_empty();
    let reading = if (j.quoted)(t) {
        Reading::Shown
    } else if inner.is_some() && t.starts_with('<') && !body.starts_with("```tool") {
        // Models that call this way write JSON into the block.
        Reading::Unclear
    } else if json && j.by_interface && !body.starts_with("```tool") {
        Reading::Unclear
    } else {
        Reading::Meant
    };
    (all && !calls.is_empty()).then(|| Block { from: lead, to: text.len(), calls, reading })
}

/// The last sentence of a text, on its last line that is not empty.
fn last_sentence(text: &str) -> &str {
    let line = text.trim_end().rsplit('\n').next().unwrap_or("");
    let line = &line[floor_boundary(line, line.len().saturating_sub(300))..];
    let ends = |(i, c): &(usize, char)| ".!?…。！？".contains(*c) && line[i + c.len_utf8()..].starts_with(char::is_whitespace);
    line.char_indices().filter(ends).last().map_or(line, |(i, c)| &line[i + c.len_utf8()..])
}

/// Words that say who does something now, and what.
static WHO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:let me|let's|let us|i|i'll|i'm|we|we'll|now|next|first|then|tôi|mình|ta|chúng ta|em|giờ|bây giờ|tiếp theo|trước hết|trước tiên|hãy)\b").unwrap()
});
const TRIES: &str = "run|runs|running|execute|executing|try|trying|test|testing|open|opening|check|checking|chạy|thử|mở|kiểm tra|thực hiện|thực thi";
const WORKS: &str = "read|reading|look|looking|list|search|find|create|creating|edit|editing|fix|fixing|update|updating|add|adding|remove|removing|delete|install|build|start|use|using|fetch|save|apply|change|replace|commit|clean|đọc|xem|liệt kê|tìm|tạo|sửa|cập nhật|thêm|xóa|xoá|cài|dựng|bắt đầu|dùng|lấy|lưu|áp dụng|đổi|thay|dọn";
static DOES: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i)\b(?:{TRIES}|{WORKS})\b")).unwrap());

/// A sentence that tells of something being done right now: "let me run it:",
/// "Đọc tệp:". Not "V4.1 writes it like this:".
fn tells_of_doing(sentence: &str) -> bool {
    static BEGINS: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i)^[\s\-*+•>#_\d.)]*(?:{TRIES}|{WORKS}|writing|ghi)\b")).unwrap());
    // Also words that belong to an explanation as well: "the model writes", "lệnh gọi".
    static SAYS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:write|writing|viết|ghi|call|calling|gọi)\b").unwrap());
    static NOUNS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:(?:tool|function|the|a|this|that) calls?|(?:lệnh|lời|cách) gọi)\b").unwrap());
    // "Ta" is "we", "người ta" is somebody else.
    static OTHERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bngười ta\b").unwrap());
    BEGINS.is_match(sentence) || (WHO.is_match(&OTHERS.replace_all(sentence, "")) && (DOES.is_match(sentence) || SAYS.is_match(&NOUNS.replace_all(sentence, ""))))
}

/// What the words in front of a call say about it. "For example:" shows one,
/// "now let me run the example:" makes one, and "V4.1 writes it like this:" may
/// be followed by either. `in_line`: the call goes on with their sentence.
fn announced(before: &str, in_line: bool) -> Reading {
    const EXAMPLE: &str = r"(?:\bexamples?\b|\bfor instance\b|\be\.g\.?|\bví dụ\b|\bchẳng hạn\b)";
    static ENDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i){EXAMPLE}(?:\s+(?:như(?: sau)?|sau(?: đây)?|này|below|here))?(?:\s*\d{{1,2}})?[*_\s]*[:：]?[*_\s]*$")).unwrap());
    static BEGINS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(r"(?i)^[\s\-*+•>#_\d.)]*(?:(?:here(?:'s| is| are)|this is|đây là|sau đây là|dưới đây là|thêm)\s+)?(?:(?:an?|one|another|một|vài|các)\s+)?(?:for\s+)?{EXAMPLE}")).unwrap()
    });
    static ANY: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("(?i){EXAMPLE}")).unwrap());
    static TRIED: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i)\b(?:{TRIES}|write|writing|viết|ghi)\b")).unwrap());
    // What a call looks like, who else makes one, or a text that holds one.
    static FORM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:(?:tool|function) calls?|like (?:this|so)|as follows|looks? like|would (?:be|look|call|write|emit|send|say)|(?:the|a|an|this|that|another|each) (?:model|assistant|agent)|(?:model|mô hình) (?:sẽ|viết|gọi|gửi|trả)|(?:it|they|you|nó|họ|bạn|người ta) (?:(?:can|could|should|may|will|would|có thể|sẽ|nên) )?(?:calls?|runs?|writes?|sends?|use|try|viết|gọi|gửi|trả|chạy|dùng|thử)|formats?|syntax|markup|snippet|contains?|says?|writes|written|emits?|lệnh gọi|lời gọi|như sau|như (?:thế )?này|thế này|sẽ là|định dạng|cú pháp|dạng|đoạn (?:này|sau|đó)|chứa|\S+ viết)\b").unwrap()
    });
    let said = last_sentence(before);
    let bare = said.trim_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '_'));
    let introduces = bare.ends_with([':', '：']) || said.trim_start().starts_with('#') || (said.trim_start().starts_with("**") && said.trim_end().ends_with("**"));
    if let Some(m) = ENDS.find(said) {
        let head = &said[..m.start()];
        return match DOES.is_match(head) && tells_of_doing(head) {
            true => Reading::Meant,
            false if TRIED.is_match(head) && (WHO.is_match(head) || DOES.is_match(head)) => Reading::Unclear,
            false => Reading::Shown,
        };
    }
    if !introduces && !in_line {
        return Reading::Meant;
    }
    if BEGINS.is_match(said) {
        return if DOES.is_match(said) || WHO.is_match(said) { Reading::Unclear } else { Reading::Shown };
    }
    if (ANY.is_match(said) || FORM.is_match(said)) && !tells_of_doing(said) { Reading::Unclear } else { Reading::Meant }
}

/// What stands behind a call besides blanks, template tokens, tags that are
/// left over (also half of one, where the reply ends) and directions like
/// `[mood: happy]`.
fn past_tokens(t: &str) -> &str {
    let half = |s: &str| {
        let plain = s.strip_prefix("</").is_some_and(|r| r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':')));
        let deepseek = || s.contains("DSML") && DSML_TAG.find(s).is_some_and(|m| m.start() == 0 && m.end() == s.len() && !s.ends_with('>'));
        (plain || deepseek()).then_some(s.len())
    };
    let mut rest = t.trim_start();
    loop {
        let n = control(rest).map(|c| c.len()).or_else(|| wrapper(rest)).or_else(|| half(rest)).unwrap_or(0);
        let next = &rest[n..];
        let next = &next[after_directions(next)..];
        if next.len() == rest.len() {
            return rest;
        }
        rest = next;
    }
}

/// How a call between these texts is meant. A model that makes a call stops
/// there: words behind it say that it may only be shown. What the model makes
/// up as the result does not count.
fn reading(before: &str, after: &str) -> Reading {
    let words = |t: &str| past_tokens(t).chars().any(char::is_alphabetic);
    let line = before.rsplit('\n').next().unwrap_or("");
    let in_line = line.trim_end().chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == ',');
    if in_line && (words(after.lines().next().unwrap_or("")) || after.starts_with(['.', ',', ';', ')'])) {
        // In the middle of a sentence.
        return if tells_of_doing(last_sentence(line)) { Reading::Unclear } else { Reading::Shown };
    }
    match announced(before, in_line) {
        Reading::Meant if !made_up(after) && words(after) => Reading::Unclear,
        r => r,
    }
}

/// What a model makes up after its own call: a result, or the next turn.
fn made_up(rest: &str) -> bool {
    static RESULT: OnceLock<Regex> = OnceLock::new();
    RESULT.get_or_init(|| Regex::new(r"^\s*(?:<\|im_end\|>\s*)?(?:</?tool_(?:response|result|output)|</?function_results?|</?observation|<\|tool_response|<\|observation\|>|<\|im_start\|>\s*(?:user|tool)|<[|｜]tool[▁_]outputs?[▁_]begin)").unwrap()).is_match(rest)
}

/// The next calls of known tools outside of code, from `from` on.
fn next_block(t: &str, from: usize, j: &Judge) -> Option<Block> {
    let code = code_ranges(t, from);
    let (mut at, mut tries) = (from, 0);
    while let Some(p) = t[at..].find(['<', '[']).map(|p| at + p) {
        at = p + 1;
        if in_code(&code, p) || begins_call(&t[p..]) == Some(false) {
            continue;
        }
        tries += 1;
        if tries > MAX_CALLS {
            break;
        }
        let deepseek = DSML_TAG.find_at(t, p).is_some_and(|m| m.start() == p);
        let Some((calls, pieces, to)) = block_at(t, p, &|n| (j.known)(n, deepseek)) else { continue };
        if calls.is_empty() {
            at = to;
            continue;
        }
        // One by one: the wrapper may be the model's own, and so may the next call.
        let reading = match pieces.iter().filter(|(a, b)| (j.quoted)(&t[*a..*b])).count() {
            0 => reading(&t[..p], &t[to..]),
            n if n == pieces.len() => Reading::Shown,
            _ => Reading::Unclear,
        };
        return Some(Block { from: p, to, calls, reading });
    }
    None
}

/// Finds tool calls written as text: `<tool_call>` with JSON (Hermes, Qwen),
/// with `<function=…>` (Qwen3-Coder) or `<arg_key>` (GLM), `<invoke …>`
/// (Anthropic, MiniMax, DeepSeek's DSML), the tokens of Kimi, DeepSeek, Gemma,
/// Granite and gpt-oss, `[TOOL_CALLS]` (Mistral), `<|python_tag|>` (Llama), and
/// plain JSON or a code block when it is the whole answer.
///
/// Names nobody knows are no calls (`known` gets `read_file` for
/// `functions.read_file:0`). Run it on the finished answer, together with what
/// stood before the output limit cut it, and only when the provider sent no
/// call of its own.
pub fn call_blocks(text: &str, j: &Judge) -> Vec<Block> {
    if let Some(b) = whole_answer(text, j) {
        return vec![b];
    }
    let (mut out, mut calls, mut at) = (Vec::new(), 0, 0);
    while calls < MAX_CALLS {
        let Some(b) = next_block(text, at, j) else { break };
        (calls, at) = (calls + b.calls.len(), b.to);
        let over = b.reading != Reading::Shown && made_up(&text[b.to..]);
        out.push(b);
        if over {
            break;
        }
    }
    out
}

/// Takes the calls of `blocks` out of `text`, and what the model made up behind
/// the last one.
pub fn take_calls(text: &str, blocks: &[Block]) -> Option<Found> {
    let last = blocks.last()?;
    let mut found = Found::default();
    let mut at = 0;
    for b in blocks {
        found.text.push_str(&text[at..b.from]);
        found.markup.push(text[b.from..b.to].trim().to_string());
        found.calls.extend(b.calls.iter().cloned());
        at = b.to;
    }
    if !made_up(&text[last.to..]) {
        found.text.push_str(&text[at..]);
    }
    found.text = found.text.trim().to_string();
    Some(found)
}

/// A call at the very end of a model's reasoning: it forgot to stop thinking
/// before it made the call. Only calls in tags with complete arguments, and only
/// the last block: what stands before it was thought about, not asked for.
pub fn call_at_end(reasoning: &str, j: &Judge) -> Option<Block> {
    let mut at = 0;
    while let Some(b) = next_block(reasoning, at, j) {
        let rest = &reasoning[b.to..];
        if rest.trim().is_empty() || ends_in_tokens(rest) {
            let whole = b.calls.iter().all(|(_, a)| matches!(parse_args(a), Parsed::Good(Value::Object(_)) | Parsed::Mended(Value::Object(_))));
            return Some(b).filter(|_| whole);
        }
        at = b.to;
    }
    None
}

/// The call a reply is stuck in: the passage that comes again and again from
/// `good` on (see [`LoopWatch::good`]) is one call and nothing else. A model
/// that only turns a call over in its mind says more between the copies.
pub fn repeated_call(text: &str, good: usize, j: &Judge) -> Option<Block> {
    let good = floor_boundary(text, good.min(text.len()));
    let b = call_at_end(&text[..good], j)?;
    text[good..].trim_start().starts_with(text[b.from..b.to].trim()).then_some(b)
}

/// The last call of a block stands there without its end tag, right behind one
/// of its arguments. In a reply that was cut off the next one may be missing.
pub fn is_unclosed(markup: &str) -> bool {
    let t = markup.trim_end();
    t.ends_with("parameter>") || t.ends_with("</arg_value>")
}

// ------------------------------------------------ what is left of broken calls

/// Tags of DeepSeek's calls in all their spellings, also cut off at the end of
/// the text, and tags that lost their first character.
static DSML_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<\s?/?\s?[｜|]{1,2}\s?DSML(?:\s?[｜|]{1,2})?(?:[^<>\n]*>|\s?\w*$)?|｜{1,2}\s?DSML\s?｜{1,2}\s?/?\s?(?:invoke|parameter|tool_calls?|function_calls|calls)\b(?:[^<>\n]*>)?").unwrap()
});

#[derive(Clone, Copy)]
struct CallTag<'a> {
    from: usize,
    to: usize,
    text: &'a str,
}

impl<'a> CallTag<'a> {
    fn new(m: regex::Match<'a>) -> Self {
        Self { from: m.start(), to: m.end(), text: m.as_str() }
    }

    /// `invoke`, `parameter`, `calls` …, or what there is of it.
    fn word(&self) -> &'a str {
        let r = self.text.split("DSML").nth(1).unwrap_or("").trim_start_matches(|c: char| !c.is_ascii_alphabetic());
        &r[..r.find(|c: char| !(c.is_ascii_alphabetic() || c == '_')).unwrap_or(r.len())]
    }

    fn closes(&self) -> bool {
        self.text.trim_start_matches(['<', ' ']).starts_with('/')
    }

    /// The text does not end inside of it.
    fn whole(&self) -> bool {
        self.text.ends_with('>')
    }

    /// What follows it belongs to the call.
    fn opens_value(&self) -> bool {
        !self.closes() && matches!(self.word(), "invoke" | "parameter")
    }
}

/// Whether a tag of DeepSeek's calls between these texts is only talked about.
fn is_mentioned(before: &str, tag: &str, after: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or("").trim();
    let bullet = is_item(before) || matches!(line, "-" | "*" | "+" | "•") || (!line.is_empty() && line.bytes().all(|b| b == b'#'));
    let quoted = line.ends_with(['"', '“', '‘', '«', '(']);
    // The value of a parameter may begin with anything.
    let goes_on = !tag.contains("parameter") && after.trim_start_matches([' ', '\t']).starts_with([':', '—', '–', ',', '.', ';', ')', '"', '”', '’', '»', '|', '→', '=']);
    bullet || quoted || goes_on || reading(before, after) == Reading::Shown
}

/// The words in front speak of a tag: "Thẻ mở của V4.1 là", "The closing tag:".
fn speaks_of_tags(before: &str) -> bool {
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:tags?|markers?|markup|tokens?|thẻ|ký hiệu|dấu)\b|DSML").unwrap());
    // "Opening" is something done as well.
    static ENDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:opening|closing|start|end) (?:tags?|markers?|tokens?)\b").unwrap());
    let said = last_sentence(before);
    ENDS.is_match(said) || (TAGS.is_match(said) && !tells_of_doing(said))
}

/// DeepSeek's call markup that is left in a text and belongs together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leftover {
    pub from: usize,
    pub to: usize,
    /// It is what is left of a call. Else the text may only be about it.
    pub lost: bool,
    /// Nothing but end tags: a parser took the rest.
    pub stray: bool,
}

/// DeepSeek's call markup in `text` that stands there in earnest and that
/// [`call_blocks`] could not read. A tag with words around it is only
/// mentioned; one that begins a line, or ends the text, is markup. `shown` are
/// the places of calls that were read: what is a mere example as a whole is not
/// broken for it.
pub fn leftovers(text: &str, shown: &[(usize, usize)], quoted: &dyn Fn(&str) -> bool) -> Vec<Leftover> {
    if !text.contains("DSML") {
        return Vec::new();
    }
    let code = code_ranges(text, 0);
    let tags: Vec<CallTag> = DSML_TAG.find_iter(text).filter(|m| !in_code(&code, m.start()) && !in_code(shown, m.start())).map(CallTag::new).collect();
    // Nothing but blanks or dots between two tags, or a value. The one of a
    // whole call stands on lines of its own, behind "<… invoke …> opens a call"
    // there is none.
    let joined = |a: &CallTag, b: &CallTag| {
        let between = &text[a.to..b.from];
        between.trim().trim_matches(['.', '…']).is_empty() || (a.opens_value() && b.closes() && (a.word() == "parameter" || !between.starts_with(' ')))
    };
    let mut out = Vec::new();
    let (mut i, mut talk) = (0, false);
    while i < tags.len() {
        let mut z = i;
        while tags.get(z + 1).is_some_and(|n| joined(&tags[z], n)) {
            z += 1;
        }
        let (first, last, all) = (tags[i], tags[z], &tags[i..=z]);
        let (before, behind) = (&text[..first.from], past_tokens(&text[last.to..]));
        let line = before.rsplit('\n').next().unwrap_or("");
        // "I look.<｜DSML｜": glued to the end of a sentence it is none of its words.
        let in_line = !line.trim().is_empty() && !line.ends_with(['.', '!', '?', '…', '。', '！', '？']);
        let single = all.len() == 1 && first.whole();
        let named = first.opens_value() && first.text.contains("name");
        let mentioned = is_mentioned(before, first.text, &text[first.to..])
            || (single && in_line && !named && (talk || !behind.is_empty()))
            || (single && (in_line || !behind.is_empty()) && speaks_of_tags(before))
            || (all.len() > 1 && quoted(&text[first.from..last.to]));
        talk |= mentioned;
        if !mentioned {
            let said = !before.trim().is_empty();
            let lost = if !last.whole() {
                // "The mark is <｜DSML｜"
                !(in_line && speaks_of_tags(before))
            } else if last.opens_value() {
                // `The tag: <… invoke name="x">`, or `<… invoke name="x"> opens a call`
                let words = last.word() == "invoke" && text[last.to..].strip_prefix(' ').is_some_and(|r| r.trim_start().starts_with(char::is_alphabetic));
                !(words || (single && in_line))
            } else if last.closes() {
                // `name="$TOOL"` is a pattern to fill in.
                let pattern = all.iter().any(|t| t.word() == "invoke" && attribute(t.text, "name").is_some_and(|n| !is_name(bare_name(&n))));
                behind.is_empty() && !(said && pattern)
            } else {
                !said || (behind.is_empty() && line.trim().is_empty())
            };
            let to = if lost && !last.closes() { tags.get(z + 1).map_or(text.len(), |t| t.from) } else { last.to };
            out.push(Leftover { from: first.from, to, lost, stray: all.iter().all(CallTag::closes) });
        }
        i = z + 1;
    }
    out
}

/// `text` from `from` on without these places (in order), and without the
/// blanks in front of each.
pub fn without(text: &str, places: &[(usize, usize)], from: usize) -> String {
    if places.is_empty() {
        return text[from..].to_string();
    }
    let (mut out, mut at) = (String::new(), from);
    for (a, b) in places {
        out.push_str(&text[at..(*a).max(at)]);
        out.truncate(out.trim_end().len());
        at = at.max(*b);
    }
    format!("{out}{}", &text[at..]).trim_end().to_string()
}

/// Arguments that a server's parser read over: what stands behind the end tag
/// of a value inside of that value.
enum ReadOver {
    /// Nothing but end tags, or the arguments that came next.
    Arguments(Map<String, Value>),
    /// Another call.
    Call,
    /// Words: a text about this markup.
    Text,
}

fn read_over(t: &str) -> ReadOver {
    let mut args = Map::new();
    let tags: Vec<CallTag> = DSML_TAG.find_iter(t).map(CallTag::new).collect();
    let mut i = 0;
    while i < tags.len() {
        let tag = tags[i];
        let mut end = tag.to;
        if !tag.closes() {
            let Some(name) = attribute(tag.text, "name").filter(|_| tag.word() == "parameter" && tag.whole()) else { return ReadOver::Call };
            // Its own end tag is missing where the parser stopped at last.
            let close = (i + 1..tags.len()).find(|k| tags[*k].closes() && tags[*k].word() == "parameter");
            end = close.map_or(t.len(), |k| tags[k].from);
            let text = &t[tag.to..end];
            let json = attribute(tag.text, "string").as_deref() == Some("false");
            args.insert(name, if json { serde_json::from_str(text.trim()).unwrap_or_else(|_| json!(text)) } else { json!(text) });
            i = close.unwrap_or(tags.len());
        } else {
            i += 1;
        }
        let next = tags.get(i).map_or(t.len(), |n| n.from);
        if !t[end..next].trim().is_empty() {
            return ReadOver::Text;
        }
    }
    ReadOver::Arguments(args)
}

/// The arguments of a call without the DeepSeek tags that a server's parser left
/// at their end or in a value. A value ends at its own end tag, which comes
/// before every other tag; arguments the parser read into the value are put
/// where they belong when `takes` knows them. `None`: something is missing, and
/// guessing it could run the wrong thing.
pub fn clean_arguments(raw: &str, takes: &dyn Fn(&str) -> bool) -> Option<String> {
    if !raw.contains("DSML") {
        return Some(raw.to_string());
    }
    let from = skip_blanks(raw, 0);
    let end = json_end(raw, from).ok().filter(|e| serde_json::from_str::<Value>(&raw[from..*e]).is_ok());
    let (kept, mut value, good) = match end {
        // What stands behind the arguments is only markup.
        Some(e) if raw[e..].trim().is_empty() || raw[e..].contains("DSML") => (&raw[from..e], serde_json::from_str(&raw[from..e]).ok()?, true),
        _ => match parse_args(raw) {
            Parsed::Good(v) | Parsed::Mended(v) => (raw, v, false),
            _ => return None,
        },
    };
    let mut changed = false;
    if let Some(args) = value.as_object_mut() {
        let mut more = Map::new();
        let given: Vec<String> = args.keys().cloned().collect();
        for v in args.values_mut() {
            let Some(s) = v.as_str() else { continue };
            // Its own end tag, also cut off at the end of the value. A text that
            // is about this markup begins with another one.
            let own = |t: &CallTag| t.closes() && if t.whole() { t.word() == "parameter" } else { "parameter".starts_with(t.word()) };
            let Some(tag) = DSML_TAG.find(s).map(CallTag::new).filter(own) else { continue };
            match read_over(&s[tag.from..]) {
                ReadOver::Text => continue,
                ReadOver::Call => return None,
                ReadOver::Arguments(a) if a.keys().any(|k| given.contains(k)) => continue,
                ReadOver::Arguments(a) if !a.keys().all(|k| takes(k)) => return None,
                ReadOver::Arguments(a) => more.extend(a),
            }
            *v = json!(s[..tag.from]);
            changed = true;
        }
        args.extend(more);
    }
    if !good && value.to_string().contains("DSML") {
        return None;
    }
    Some(if changed || !good { value.to_string() } else { kept.to_string() })
}

// ------------------------------------------------ holding calls back on screen

/// What calls begin with; gpt-oss' heads are no fixed text.
fn openers() -> &'static [String] {
    static ALL: OnceLock<Vec<String>> = OnceLock::new();
    ALL.get_or_init(|| {
        let fixed = ["<tool_call>", "<function=", "<|tool_call", "<\u{ff5c}tool", "<|tool\u{2581}", "<tool\u{2581}call", "<tool_call_begin", "<tool_calls_begin", "<|python_tag|>", "[TOOL_CALLS]"];
        let (dsml, plain): (Vec<&str>, Vec<&str>) = INVOKE_PREFIXES.iter().partition(|p| p.contains("DSML"));
        let family = plain.into_iter().flat_map(|p| ["invoke ", "function_calls>", "tool_calls>", "tool_call>"].map(|w| format!("<{p}{w}")));
        // DeepSeek's mark says enough, also in an end tag that was left over.
        let marks = dsml.into_iter().flat_map(|p| ["<", "</"].map(|b| format!("{b}{}", p.trim_end())));
        let halves = ["", " "].into_iter().flat_map(|b| ["invoke", "parameter", "calls>", "tool_call", "function_calls"].map(|w| format!("｜DSML｜{b}{w}")));
        fixed.into_iter().map(String::from).chain(family).chain(marks).chain(halves).collect()
    })
}

/// Whether `t`, from a `<` or `[` on, begins a call. `None`: it may.
fn begins_call(t: &str) -> Option<bool> {
    if let Some(r) = t.strip_prefix("<tool_call>") {
        let r = r.trim_start();
        let name = r.find(|c| !name_char(c)).unwrap_or(r.len());
        return match r.chars().next() {
            None => None,
            Some('{' | '[' | '<') => Some(true),
            Some(_) if name == 0 => Some(false),
            // GLM has the tool's name here, alone on its line.
            Some(_) => match r[name..].trim_start_matches([' ', '\t', '\r']).chars().next() {
                None => None,
                c => Some(matches!(c, Some('\n' | '<' | '{'))),
            },
        };
    }
    if openers().iter().any(|o| t.starts_with(o.as_str())) {
        return Some(true);
    }
    match harmony_head(t) {
        Head::Call(..) => Some(true),
        Head::Cut => None,
        _ if openers().iter().any(|o| o.starts_with(t)) => None,
        _ => Some(false),
    }
}

/// The same for an answer that starts with `{`, `[` or a code fence: it may be
/// a call as long as its keys are those of one.
fn begins_json_call(t: &str) -> Option<bool> {
    const OTHERS: [&str; 3] = ["type", "id", "tool_calls"];
    if t.starts_with('`') {
        let Some(r) = t.strip_prefix("```") else { return if "```".starts_with(t) { None } else { Some(false) } };
        return match r.split_once('\n') {
            None if CALL_FENCES.iter().any(|l| l.starts_with(r.trim())) => None,
            Some((lang, body)) if CALL_FENCES.contains(&lang.trim()) => match body.trim_start() {
                "" => None,
                b if b.starts_with(['{', '[']) => begins_json_call(b),
                b if b.starts_with('<') => begins_call(b),
                _ => Some(false),
            },
            _ => Some(false),
        };
    }
    let t = t.trim_start_matches(|c: char| c == '[' || c.is_whitespace());
    if !t.starts_with('{') {
        return if t.is_empty() { None } else { Some(false) };
    }
    let b = t.as_bytes();
    // `level`: where the keys of the call are; `key`: one comes next.
    let (mut depth, mut level, mut key, mut last, mut i) = (0, 1, false, "", 0);
    while i < b.len() {
        match b[i] {
            b'"' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != b'"' {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let word = t.get(i + 1..j.min(b.len())).unwrap_or("");
                if key {
                    let all = || NAME_KEYS.iter().chain(&ARG_KEYS).chain(&OTHERS);
                    if j >= b.len() {
                        return if all().any(|k| k.starts_with(word)) { None } else { Some(false) };
                    }
                    if ARG_KEYS.contains(&word) {
                        return Some(true);
                    }
                    if !all().any(|k| *k == word) {
                        return Some(false);
                    }
                    key = false;
                    last = word;
                }
                i = j;
            }
            c @ (b'{' | b'[') => {
                depth += 1;
                key = c == b'{' && (depth == 1 || matches!(last, "function" | "tool_calls"));
                level = if key { depth } else { level };
            }
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(false);
                }
            }
            b',' if depth == level => key = true,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Holds back streamed answer text that may be a tool call, or a control token
/// at its end, until it is clear that it is neither.
///
/// Show what `push` returns. At the end ask [`call_blocks`] about the whole
/// answer: when it finds nothing, show what `finish` returns.
#[derive(Debug, Default)]
pub struct CallHold {
    held: String,
    /// A call has begun: the rest waits for the end.
    sure: bool,
    lines: Lines,
    /// What was shown, as long as it can be no more than directions.
    opening: String,
    /// The text is reasoning: only calls in tags count, and template tokens stay.
    thoughts: bool,
}

impl CallHold {
    pub fn new() -> Self {
        Self::default()
    }

    /// For streamed reasoning, where a model that forgets to stop thinking
    /// writes its call.
    pub fn for_thoughts() -> Self {
        Self { thoughts: true, ..Self::default() }
    }

    /// For the rest of an answer that was cut off behind `text`.
    pub fn behind(text: &str) -> Self {
        let mut lines = Lines::default();
        lines.push(text);
        Self { lines, opening: text[..floor_boundary(text, text.len().min(204))].to_string(), ..Self::default() }
    }

    /// A call has begun: everything from there on is held back.
    pub fn holds_call(&self) -> bool {
        self.sure
    }

    /// What is held back now.
    pub fn held(&self) -> &str {
        &self.held
    }

    pub fn push(&mut self, delta: &str) -> String {
        self.held.push_str(delta);
        if self.sure {
            return String::new();
        }
        let text = std::mem::take(&mut self.held);
        let mut rest = text.as_str();
        let mut shown = String::new();
        while !rest.is_empty() {
            let blanks = rest.len() - rest.trim_start().len();
            let rest_of_opening = if self.opening.len() <= 200 { &self.opening[after_directions(&self.opening)..] } else { "x" };
            let start = rest_of_opening.is_empty();
            let plain = if start && !self.thoughts && blanks == 0 && rest.starts_with(['{', '[', '`']) { begins_json_call(rest) } else { Some(false) };
            let p = match rest.find(['<', '[', '｜']).unwrap_or(rest.len()) {
                _ if start && blanks > 0 => blanks,
                // Behind "[mood: happy]" the answer still has to begin.
                p if rest_of_opening.starts_with('[') => rest.find(']').map_or(p, |e| p.min(e + 1)),
                p => p,
            };
            let n = match plain {
                Some(false) if p > 0 => p,
                Some(false) => {
                    let code = self.lines.in_block() || self.lines.in_span();
                    match if code { Some(false) } else { begins_call(rest) } {
                        Some(false) if code || self.thoughts || !ends_in_tokens(rest) => rest.chars().next().map_or(1, char::len_utf8),
                        Some(true) => {
                            self.sure = true;
                            break;
                        }
                        _ => break,
                    }
                }
                sure => {
                    self.sure = sure.is_some();
                    break;
                }
            };
            shown.push_str(&rest[..n]);
            self.lines.push(&rest[..n]);
            if self.opening.len() <= 200 {
                self.opening.push_str(&rest[..n]);
            }
            rest = &rest[n..];
        }
        self.held = rest.to_string();
        shown
    }

    /// What was held back and is text after all.
    pub fn finish(&mut self) -> String {
        self.sure = false;
        strip_control_tokens(&std::mem::take(&mut self.held))
    }
}

/// True while `text` (the answer so far, or its end that was not shown yet)
/// may be the beginning of a call, so it has to be held back. [`CallHold`]
/// does this piece by piece.
pub fn may_start_call(text: &str) -> bool {
    let mut hold = CallHold::new();
    hold.push(text);
    !hold.held.is_empty()
}

// ----------------------------------------------------------- control tokens

/// A control token and its length, with the role named behind it.
enum Control {
    /// Begins the model's own turn.
    Start(usize),
    End(usize),
    /// Begins somebody else's turn: the model goes on with one it made up.
    Other(usize),
    /// GLM's frame around a final answer, and what is left of calls the server took out.
    Debris(usize),
}

impl Control {
    fn len(&self) -> usize {
        match self {
            Control::Start(n) | Control::End(n) | Control::Other(n) | Control::Debris(n) => *n,
        }
    }
}

/// The mark of length `n` at the start of `s` begins the turn of the role that follows it.
fn turn_of(s: &str, n: usize) -> Control {
    let r = s[n..].trim_start_matches(' ');
    let word = r.len() - r.trim_start_matches(|c: char| c.is_ascii_alphabetic()).len();
    let mut end = s.len() - r.len() + word;
    end += token(&s[end..]).filter(|(k, _)| k == "end_header_id").map_or(0, |(_, n)| n);
    match r[..word].to_ascii_lowercase().as_str() {
        "assistant" | "model" => Control::Start(end),
        "user" | "system" | "tool" | "ipython" | "human" => Control::Other(end),
        _ => Control::Start(n),
    }
}

/// The control token at the start of `s`.
fn control(s: &str) -> Option<Control> {
    if let Some((key, n)) = token(s) {
        return match key.as_str() {
            "im_start" | "start" | "start_header_id" | "start_of_turn" => Some(turn_of(s, n)),
            "im_end" | "eot_id" | "eom_id" | "end_of_text" | "endoftext" | "end_of_sentence" | "eot" | "eos" | "end_of_turn" | "endofturn" | "end" | "return" | "endofprompt" | "pad" => Some(Control::End(n)),
            "begin_of_text" | "begin_of_sentence" | "channel" | "message" | "assistant" | "end_header_id" => Some(Control::Start(n)),
            "user" | "system" | "observation" => Some(Control::Other(n)),
            "begin_of_box" | "end_of_box" => Some(Control::Debris(n)),
            "tool_calls_end" | "tool_calls_section_end" | "tool_call_end" => Some(Control::End(n)),
            _ => None,
        };
    }
    let n = s.find(['>', ']']).filter(|n| *n <= 16)? + 1;
    match &s[..n] {
        "</s>" | "<eos>" | "<end_of_turn>" | "<pad>" | "<tool_call>" | "</tool_call>" | "</tool_calls>" => Some(Control::End(n)),
        "<s>" | "<bos>" | "[/INST]" => Some(Control::Start(n)),
        "<start_of_turn>" => Some(turn_of(s, n)),
        "[INST]" => Some(Control::Other(n)),
        _ => None,
    }
}

/// `s` may be the beginning of a control token (see [`control`]).
fn begins_control(s: &str) -> bool {
    const TAGS: [&str; 12] = ["</s>", "<s>", "<eos>", "<bos>", "<pad>", "<end_of_turn>", "<start_of_turn>", "<tool_call>", "</tool_call>", "</tool_calls>", "[INST]", "[/INST]"];
    const NAMES: [&str; 32] = [
        "im_start", "im_end", "start", "end", "start_header_id", "end_header_id", "start_of_turn", "end_of_turn", "endofturn", "eot_id", "eom_id", "eot", "eos", "end_of_text", "endoftext", "end_of_sentence", "return", "endofprompt", "pad", "begin_of_text", "begin_of_sentence", "channel", "message",
        "assistant", "user", "system", "observation", "begin_of_box", "end_of_box", "tool_calls_end", "tool_calls_section_end", "tool_call_end",
    ];
    if TAGS.iter().any(|t| t.starts_with(s)) {
        return true;
    }
    let Some(t) = s.strip_prefix(['<']).filter(|t| t.starts_with(['|', '｜'])) else { return false };
    let word: String = t.trim_matches(['|', '｜']).chars().take(40).map(|c| if c == '▁' { '_' } else { c.to_ascii_lowercase() }).collect();
    NAMES.iter().any(|n| n.starts_with(word.as_str()))
}

/// `t` holds nothing but control tokens, as far as it goes: the answer may end here.
fn ends_in_tokens(t: &str) -> bool {
    const ROLES: [&str; 7] = ["assistant", "model", "user", "system", "tool", "ipython", "human"];
    let (mut rest, mut opens) = (t.trim_start(), false);
    while let Some(token) = control(rest) {
        opens = matches!(token, Control::Start(_));
        rest = rest[token.len()..].trim_start();
    }
    rest.is_empty() || begins_control(rest) || (opens && ROLES.iter().any(|r| r.starts_with(rest)))
}

/// Control tokens that leaked into an answer (`<|im_end|>`, `<|eot_id|>`,
/// `</s>` …), removed. Where the model goes on with a turn it made up for the
/// user, the answer ends. Tokens in code, or mentioned in a sentence, stay.
pub fn strip_control_tokens(text: &str) -> String {
    if !text.contains(['<', '[']) {
        return text.to_string();
    }
    let code = code_ranges(text, 0);
    let mut out = String::with_capacity(text.len());
    // Copied or dropped up to `at`.
    let (mut at, mut i, mut removed) = (0, 0, false);
    while let Some(p) = text[i..].find(['<', '[']).map(|p| i + p) {
        i = p + 1;
        if in_code(&code, p) {
            continue;
        }
        let Some(token) = control(&text[p..]) else { continue };
        let before = &text[at..p];
        let after = &text[p + token.len()..];
        let line = text[..p].rsplit('\n').next().unwrap_or("");
        // Right at the start, or right behind another token.
        let joined = before.trim().is_empty() && (removed || at == 0);
        let alone = line.trim().is_empty() && after.lines().next().is_none_or(|l| l.trim().is_empty());
        let next_token = control(after.trim_start()).is_some();
        let tag = |t: &str| text[p..].starts_with(t);
        let opened = |t: &str| before.contains(t) || out.contains(t);
        let at_end = next_token || ends_in_tokens(after);
        // "1. <|im_end|>" and nothing else is an answer, no list.
        let said = if at_end && is_number(before) && out.trim().is_empty() { "" } else { &text[..p] };
        let meant = match token {
            Control::Debris(_) => true,
            // <s>…</s> is also struck out text.
            Control::Start(_) if tag("<s>") => joined && after.find("</s>").is_none_or(|e| ends_in_tokens(&after[e..])),
            Control::End(_) if tag("</s>") && (opened("<s>") || !at_end) => false,
            // Left over from a call the server took out.
            Control::End(_) if tag("<tool_call>") || tag("</tool_call") => !opened("<tool_call") && at_end && is_meant(said, "", true) == Some(true),
            Control::Start(_) => joined || (alone && tag("<")),
            Control::End(_) => (joined && removed) || is_meant(said, if next_token { "" } else { after }, true) == Some(true),
            Control::Other(_) if (joined && removed) || (alone && tag("<")) => {
                out.push_str(before);
                return out.trim().to_string();
            }
            Control::Other(_) => false,
        };
        if meant {
            out.push_str(before);
            at = p + token.len();
            i = at;
            removed = true;
        }
    }
    if !removed {
        return text.to_string();
    }
    out.push_str(&text[at..]);
    out.trim().to_string()
}

// -------------------------------------------------------------- repetition

/// A stream is looked at for the first time after this many characters:
/// "write it 100 times" has to go through.
const FIRST_CHECK: usize = 16_000;
/// Only the end of a long text is looked at.
const TAIL: usize = 64_000;
const WINDOW: usize = 60;
const MIN_REPEATS: usize = 5;
/// Shorter texts prove nothing.
const MIN_TEXT: usize = 400;
/// Blank characters in a row that are no layout any more.
const MAX_BLANKS: usize = 4_096;

fn floor_boundary(t: &str, mut i: usize) -> usize {
    while !t.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// What stands between `marks` in `t`, with where it begins; blank pieces are left out.
fn pieces<'a>(t: &'a str, marks: &[&str]) -> Vec<(usize, &'a str)> {
    let b = t.as_bytes();
    let mut out = Vec::new();
    let (mut from, mut i) = (0, 0);
    while i < b.len() {
        match marks.iter().find(|m| b[i..].starts_with(m.as_bytes())) {
            Some(m) => {
                out.push((from, &t[from..i]));
                i += m.len();
                from = i;
            }
            None => i += 1,
        }
    }
    out.push((from, &t[from..]));
    out.retain(|(_, p)| !p.trim().is_empty());
    out
}

/// Where a text starts over that is one passage again and again for at least
/// half of its length: a passage at least five times in a row, one line, or
/// the same 60 bytes. Records that share a frame (tables, YAML, test cases)
/// have mostly different lines and are none.
///
/// Numbers after the repetition guards of Hermes Agent and OpenClaw (MIT).
fn repetition(t: &str) -> Option<usize> {
    let half = t.len().div_ceil(2);
    if let Some(at) = same_passage(t, half) {
        return Some(at);
    }
    // Lines, also those of a file inside a JSON string; in running text its sentences.
    let mut parts = pieces(t, &["\n", "\\n"]);
    if parts.len() < MIN_REPEATS {
        parts = pieces(t, &["\n", "\\n", "}", ";", ".", "!", "?", "\u{3002}", "\u{ff01}", "\u{ff1f}"]);
    }
    let mut seen: HashMap<&str, (usize, usize)> = HashMap::new();
    for (at, p) in &parts {
        let e = seen.entry(p.trim()).or_insert((0, 0));
        e.0 += 1;
        if e.0 == 2 {
            e.1 = *at;
        }
    }
    if parts.len() >= MIN_REPEATS && seen.len() * 2 > parts.len() {
        return None;
    }
    let line = seen.iter().find(|(p, (n, _))| *n >= MIN_REPEATS && p.len() * n >= half).map(|(_, (_, second))| *second);
    line.or_else(|| same_window(t, half))
}

/// One stretch of 60 bytes that comes so often that it covers half of the text.
fn same_window(t: &str, half: usize) -> Option<usize> {
    const BASE: u64 = 1_000_003;
    let b = t.as_bytes();
    let need = MIN_REPEATS.max(half.div_ceil(WINDOW));
    let top = BASE.wrapping_pow(WINDOW as u32);
    let mut seen: HashMap<u64, (usize, usize, usize)> = HashMap::with_capacity(b.len() / 8);
    let (mut hash, mut blanks) = (0u64, 0usize);
    for (i, c) in b.iter().enumerate() {
        hash = hash.wrapping_mul(BASE).wrapping_add(*c as u64 + 1);
        if i >= WINDOW {
            hash = hash.wrapping_sub(top.wrapping_mul(b[i - WINDOW] as u64 + 1));
        }
        blanks = if c.is_ascii_whitespace() { blanks + 1 } else { 0 };
        // Padding is no passage.
        if i + 1 < WINDOW || blanks >= WINDOW {
            continue;
        }
        let from = i + 1 - WINDOW;
        let (count, end, second) = seen.entry(hash).or_insert((0, 0, 0));
        if *count > 0 && from < *end {
            continue;
        }
        *count += 1;
        *end = i + 1;
        if *count == 2 {
            *second = from;
        }
        if *count >= need {
            return Some(floor_boundary(t, *second));
        }
    }
    None
}

/// The text ends in a passage that came at least five times in a row and
/// covers half of it.
fn same_passage(t: &str, half: usize) -> Option<usize> {
    let b = t.as_bytes();
    let from = floor_boundary(t, b.len().checked_sub(WINDOW)?);
    let mut before = t.len();
    for _ in 0..8 {
        let p = t[..floor_boundary(t, before - 1)].rfind(&t[from..])?;
        let period = from - p;
        // Back to where the first copy begins.
        let mut left = p;
        while left > 0 && b[left - 1] == b[left - 1 + period] {
            left -= 1;
        }
        let run = b.len() - left;
        if run >= MIN_REPEATS * period && run >= half {
            return Some(floor_boundary(t, left + period));
        }
        before = p + t[from..].len();
    }
    None
}

/// Whether a reply is one passage again and again, so that going on with it
/// makes no sense. For replies the output limit cut off: a finished one may
/// well be 50 equal lines because the user wanted them.
pub fn repeats_itself(text: &str) -> bool {
    let tail = &text[floor_boundary(text, text.len().saturating_sub(TAIL))..];
    tail.len() >= MIN_TEXT && repetition(tail).is_some()
}

/// A text somebody broke off, up to where it got stuck and began its last
/// passage again. Behind a longer text the loop is less than half of it, so ever
/// longer ends are looked at.
pub fn before_it_repeats(text: &str) -> &str {
    let (mut keep, mut size) = (text.len(), MIN_TEXT);
    if keep < size {
        return text;
    }
    loop {
        let from = floor_boundary(text, text.len().saturating_sub(size));
        if let Some(at) = repetition(&text[from..]) {
            keep = from + at;
        }
        if from == 0 || size > TAIL {
            return &text[..keep];
        }
        size *= 2;
    }
}

/// Watches streamed text for a model stuck in a loop. One for the answer, one
/// for the reasoning.
#[derive(Debug)]
pub struct LoopWatch {
    tail: String,
    total: usize,
    next: usize,
    blanks: usize,
    /// Set when it repeats itself: bytes before the passage starts over.
    good: Option<usize>,
}

impl Default for LoopWatch {
    fn default() -> Self {
        Self { tail: String::new(), total: 0, next: FIRST_CHECK, blanks: 0, good: None }
    }
}

impl LoopWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// For the arguments of a call, which may be a whole file. A long table of
    /// zeros is honest, so they are looked at later than an answer.
    pub fn for_arguments() -> Self {
        Self { next: TAIL, ..Self::default() }
    }

    /// What `push` said last.
    pub fn is_stuck(&self) -> bool {
        self.good.is_some()
    }

    /// True once the text repeats itself: stop the stream.
    pub fn push(&mut self, delta: &str) -> bool {
        if self.good.is_some() {
            return true;
        }
        self.tail.push_str(delta);
        self.total += delta.len();
        let solid = delta.trim_end().len();
        self.blanks = delta.len() - solid + if solid == 0 { self.blanks } else { 0 };
        if self.blanks >= MAX_BLANKS {
            self.good = Some(self.total - self.blanks);
            return true;
        }
        if self.total < self.next {
            return false;
        }
        // The distance doubles until it is one tail, so the work stays linear.
        self.next = self.total + self.total.clamp(FIRST_CHECK, TAIL);
        let cut = floor_boundary(&self.tail, self.tail.len().saturating_sub(TAIL));
        self.tail.drain(..cut);
        self.good = repetition(&self.tail).map(|at| self.total - self.tail.len() + at);
        self.good.is_some()
    }

    /// After `push` said true: how much of the text pushed so far (in bytes)
    /// came before the passage started over. Keep that much.
    pub fn good(&self) -> usize {
        self.good.unwrap_or(self.total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(text: &str, size: usize) -> Vec<String> {
        text.chars().collect::<Vec<_>>().chunks(size.max(1)).map(|c| c.iter().collect()).collect()
    }

    /// The answer and the reasoning of a text that arrives in pieces of `size`.
    fn split(text: &str, size: usize) -> (String, String) {
        let mut f = ThinkFilter::new();
        let mut parts = Vec::new();
        for c in chunks(text, size) {
            parts.extend(f.push(&c));
        }
        parts.extend(f.finish());
        let (mut answer, mut reasoning) = (String::new(), String::new());
        for p in parts {
            match p {
                Part::Text(t) => answer.push_str(&t),
                Part::Reasoning(r) => reasoning.push_str(&r),
                Part::WasReasoning(w) => {
                    assert!(answer.ends_with(&w), "{w:?} is not the end of {answer:?}");
                    answer.truncate(answer.len() - w.len());
                    reasoning.push_str(&w);
                }
            }
        }
        (answer, reasoning)
    }

    /// Small pseudo-random numbers, the same in every run.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn reasoning_is_split_off_wherever_the_stream_is_cut() {
        let call = "<|start|>assistant<|channel|>commentary to=functions.read_file <|constrain|>json<|message|>{\"path\":\"a\"}<|call|>";
        let cases = [
            ("<think>\nOkay, người dùng chào…\n</think>\n\nChào bạn!", "Chào bạn!", "\nOkay, người dùng chào…\n\n\n"),
            ("<THINKING note=\"a > b\" n=1>x</Thinking >y", "y", "x"),
            ("<think>a</think><reason>b</reason>\nc <i>d</i>", "c <i>d</i>", "ab\n"),
            ("\n\n  <thought>a</thought>b", "b", "\n\n  a"),
            ("Let me see.\n\n<think>\nhm, 2 < 3 > 1\n</think>\n\nDone.", "Let me see.\n\nDone.", "\nhm, 2 < 3 > 1\n\n\n"),
            ("First.\n<reasoning>  \nsecond\n</reasoning>\nThird.", "First.\nThird.", "  \nsecond\n\n"),
            ("<think>it never ends <b> </thin", "", "it never ends <b> </thin"),
            ("<think/>Hi", "Hi", ""),
            ("<mm:think>a</mm:think>b", "b", "a"),
            ("</think>\n\nOnly the end came.", "Only the end came.", "\n\n"),
            ("<|channel|>analysis<|message|>We need a < b.<|end|><|start|>assistant<|channel|>final<|message|>Hello!<|return|>", "Hello!", "We need a < b."),
            ("<|start|>assistant<|channel|>analysis<|message|>Hm.<|start|>assistant<|channel|>commentary<|message|>I look.<|end|>", "I look.", "Hm."),
            ("<|channel>thought\nplan<channel|>Answer", "Answer", "\nplan"),
        ];
        for (text, answer, reasoning) in cases {
            for size in (1..14).chain([1000]) {
                assert_eq!(split(text, size), (answer.to_string(), reasoning.to_string()), "pieces of {size}: {text}");
            }
        }
        for size in [1, 5, 1000] {
            let (answer, reasoning) = split(&format!("<|channel|>analysis<|message|>Read it.<|end|>{call}"), size);
            assert_eq!((answer.as_str(), reasoning.as_str()), (call, "Read it."), "the call stays for call_blocks");
        }
        // Text does not wait longer than it has to.
        let mut f = ThinkFilter::new();
        assert_eq!(f.push("Hello a < b <b"), [Part::Text("Hello a < b <b".into())]);
        assert_eq!(f.push(" <t"), [Part::Text(" ".into())]);
        assert_eq!(f.push("d>"), [Part::Text("<td>".into())]);
        assert!(!f.in_reasoning());
    }

    #[test]
    fn an_answer_about_the_tags_stays_as_it_is() {
        for text in [
            "The `<think>` tag opens and `</think>` closes it.",
            "Use <think> to open and </think> to close.\nThat is all.",
            "```html\n<think>\nplan\n</think>\n```\nDone.",
            "~~~\n<think>\n~~~\n",
            "Example: <think>secret</think> visible",
            "Ví dụ:\n<think>bí mật</think>\nhiện ra",
            "- Opening: <think>\n- Closing: </think>\n",
            "a < b, b > c, <b>bold</b>, Vec<T>, <thinker>x</thinker>, <think-foo>, <think about it",
            "The answer may end with </think> sometimes.",
            "The closing tag is called </think>",
            "The tag \"</think>\" ends it, (</think>) too.",
            "Write `a <think> b` or `</think>`\nand see.",
            "    <think>\n    code\n    </think>\n",
            // The dot of a list's number ends no sentence.
            "The end tokens are:\n1. </think>\n2. <|im_end|>\n3) </think>\n10. </think>\nThat is all.",
            "Các thẻ đóng:\n\n1. </think>",
            // Emphasis around the name of a tag.
            "The end tokens are:\n1. **</think>**: ends the thoughts\n2. **<|im_end|>**: ends a turn",
            "**</think>** closes it, and so does ***</think>***.\n- __</think>__",
            "Thẻ đóng là:**</think>**.",
            "Harmony writes <|channel|>analysis<|message|> first.",
            "x <",
            "x </",
            "x <thin",
            "x <think",
            "x <think class=\"a",
            "",
            " \n ",
        ] {
            for size in (1..10).chain([1000]) {
                assert_eq!(split(text, size), (text.to_string(), String::new()), "pieces of {size}");
            }
        }
    }

    #[test]
    fn a_closing_tag_nobody_opened_ends_reasoning() {
        for (text, answer) in [
            ("Okay, the user greets me.\nI answer.\n</think>\n\nXin chào!", "Xin chào!"),
            ("I answer now.</think>Hello", "Hello"),
            ("I answer now. </think>\nHello", "Hello"),
            ("I say \"Hello!\"</think>\n\nHello!", "Hello!"),
            ("1. I add.\n2. It is 42. </think>\n42", "42"),
            ("It is\n42.</think>\n42", "42"),
            ("The war ended in\n1945. </think>\nIn 1945.", "In 1945."),
            ("6 times 7.\nSo the answer is\n42. </think>\n\n42", "42"),
            ("So:\n**Answer: 42**</think>\n42", "42"),
            ("It is **42**</think>**Done**", "**Done**"),
            ("It is **42**</think>**✅ Xong**", "**✅ Xong**"),
            ("**Answer:\n42**</think>**Done**", "**Done**"),
            ("I look.\n*   Again: *right*</think>* One\n* Two", "* One\n* Two"),
            ("Run `ls`.\n```\nls\n```\n</think>\n**Done**", "**Done**"),
            ("only thoughts\n</think>", ""),
            ("<think>a</think>more thoughts\n</think>\nHi", "Hi"),
        ] {
            for size in (1..10).chain([1000]) {
                let (a, r) = split(text, size);
                assert_eq!(a, answer, "pieces of {size}: {text}");
                assert!(r.contains(text.replace("<think>", "").split("</think>").next().unwrap()), "{r}");
            }
        }
    }

    #[test]
    fn nothing_but_tags_is_lost() {
        let bits = ["<think>", "</think>", "<think>\n", "\n</think>\n", "<reason>", "</reason>", "\n", " ", "ạ", "chào bạn", "a < b ", "`", "```\n", "<b>", "</b>", "\"", ". ", "<|end|>", "<|channel|>analysis<|message|>", "<thinking x='1'>", "<think/>"];
        let tags = ["<think>", "</think>", "<reason>", "</reason>", "<|end|>", "<|channel|>analysis<|message|>", "<thinking x='1'>", "<think/>"];
        let bare = |t: &str| tags.iter().fold(t.to_string(), |t, tag| t.replace(tag, ""));
        let mut dice = Dice(7);
        for _ in 0..3_000 {
            let text: String = (0..1 + dice.roll(12)).map(|_| bits[dice.roll(bits.len())]).collect();
            let whole = split(&text, 1000);
            for size in [1, 2, 3, 7] {
                assert_eq!(split(&text, size), whole, "pieces of {size}: {text:?}");
            }
            let mut f = ThinkFilter::new();
            let said: String = f
                .push(&text)
                .into_iter()
                .chain(f.finish())
                .map(|p| match p {
                    Part::Text(t) | Part::Reasoning(t) => t,
                    Part::WasReasoning(_) => String::new(),
                })
                .collect();
            assert_eq!(bare(&said), bare(&text), "{text:?}");
        }
    }

    fn known(n: &str) -> bool {
        ["read_file", "exec", "write_file", "list_dir"].contains(&n)
    }

    /// Nothing was read before, and names count as they stand.
    const JUDGE: Judge = Judge { known: &|n: &str, _: bool| known(n), exact: &|n: &str| known(n), by_interface: false, quoted: &|_: &str| false };

    /// The calls that are made, or may be.
    fn tool_calls_in_text(text: &str) -> Option<Found> {
        let blocks: Vec<Block> = call_blocks(text, &JUDGE).into_iter().filter(|b| b.reading != Reading::Shown).collect();
        take_calls(text, &blocks)
    }

    fn found(text: &str) -> Option<(String, Vec<(String, Value)>)> {
        tool_calls_in_text(text).map(|f| (f.text, f.calls.into_iter().map(|(n, a)| (n, serde_json::from_str(&a).unwrap_or(json!(format!("not JSON: {a}"))))).collect()))
    }

    /// How the first call in `text` is meant.
    fn meant(text: &str) -> Reading {
        call_blocks(text, &JUDGE).first().unwrap_or_else(|| panic!("no call: {text}")).reading
    }

    fn calls_at_end(reasoning: &str) -> Option<Found> {
        call_at_end(reasoning, &JUDGE).filter(|b| b.reading == Reading::Meant).and_then(|b| take_calls(&reasoning[..b.to], &[b]))
    }

    fn left(text: &str) -> Vec<Leftover> {
        leftovers(text, &[], &|_| false)
    }

    fn without_dsml(text: &str) -> String {
        without(text, &left(text).iter().map(|l| (l.from, l.to)).collect::<Vec<_>>(), 0)
    }

    /// Every way to write `read_file {"path": "a b.txt", …}`.
    fn formats() -> Vec<(&'static str, String, Value)> {
        let path = json!({ "path": "a b.txt" });
        let two = json!({ "path": "a b.txt", "limit": 5 });
        let typed = json!({ "path": "a b.txt", "limit": "5" });
        let obj = "{\"name\": \"read_file\", \"arguments\": {\"path\": \"a b.txt\", \"limit\": 5}}";
        let llama = "{\"name\": \"read_file\", \"parameters\": {\"path\": \"a b.txt\", \"limit\": 5}}";
        let invoke = |p: &str| {
            format!("<{p}function_calls>\n<{p}invoke name=\"read_file\">\n<{p}parameter name=\"path\">a b.txt</{p}parameter>\n<{p}parameter name=\"limit\" string=\"false\">5</{p}parameter>\n</{p}invoke>\n</{p}function_calls>")
        };
        vec![
            ("Hermes", format!("<tool_call>\n{obj}\n</tool_call>"), two.clone()),
            ("Hermes, no end tag", format!("<tool_call>{obj}"), two.clone()),
            ("Hermes, arguments as a string", "<tool_call>{\"name\": \"read_file\", \"arguments\": \"{\\\"path\\\": \\\"a b.txt\\\"}\"}</tool_call>".into(), path.clone()),
            ("Hermes, a bracket too few", format!("<tool_call>{}</tool_call>", &obj[..obj.len() - 1]), two.clone()),
            ("Hermes, a bracket too many", format!("<tool_call>\n{obj}}}\n</tool_call>"), two.clone()),
            ("Hermes, single quotes", "<tool_call>{'name': 'read_file', 'arguments': {'path': 'a b.txt'}}</tool_call>".into(), path.clone()),
            ("Qwen3-Coder", "<tool_call>\n<function=read_file>\n<parameter=path>\na b.txt\n</parameter>\n<parameter=limit>\n5\n</parameter>\n</function>\n</tool_call>".into(), typed.clone()),
            ("Qwen3-Coder, bare", "<function=read_file><parameter=path>a b.txt</parameter><parameter=limit>5</parameter></function>".into(), typed.clone()),
            ("Qwen3-Coder, no end tags", "<function=read_file>\n<parameter=path>\na b.txt\n</parameter>".into(), path.clone()),
            ("Qwen3-Coder, values not closed", "<function=read_file>\n<parameter=path>\na b.txt\n<parameter=limit>\n5\n</function>".into(), typed.clone()),
            ("Llama 3.1", "<function=read_file>{\"path\": \"a b.txt\", \"limit\": 5}</function>".into(), two.clone()),
            ("Llama 3", format!("<|python_tag|>{llama}"), two.clone()),
            ("plain JSON", llama.into(), two.clone()),
            ("plain JSON list", format!("[{obj}]"), two.clone()),
            ("OpenAI's JSON", "{\"type\": \"function\", \"function\": {\"name\": \"read_file\", \"arguments\": \"{\\\"path\\\": \\\"a b.txt\\\"}\"}}".into(), path.clone()),
            ("json block", format!("```json\n{obj}\n```"), two.clone()),
            ("tool_call block", format!("```tool_call\n{obj}\n```\n"), two.clone()),
            ("Kimi", "<|tool_calls_section_begin|><|tool_call_begin|>functions.read_file:0<|tool_call_argument_begin|>{\"path\": \"a b.txt\"}<|tool_call_end|><|tool_calls_section_end|>".into(), path.clone()),
            ("DeepSeek V3.1", "<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>read_file<｜tool▁sep｜>{\"path\": \"a b.txt\"}<｜tool▁call▁end｜><｜tool▁calls▁end｜>".into(), path.clone()),
            ("DeepSeek V3", "<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>read_file\n```json\n{\"path\": \"a b.txt\"}\n```<｜tool▁call▁end｜><｜tool▁calls▁end｜>".into(), path.clone()),
            ("DeepSeek, other spelling", "<|tool_calls_begin|><tool_call_begin|>read_file<|tool_sep|>{\"path\": \"a b.txt\"}<|tool_call_end|>".into(), path.clone()),
            ("DeepSeek V3.2", invoke("｜DSML｜"), two.clone()),
            ("DeepSeek V4", invoke("｜DSML｜").replace("function_calls>", "tool_calls>"), two.clone()),
            ("DeepSeek V4.1", "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"read_file\">\n<｜DSML｜ parameter name=\"path\" string=\"true\">a b.txt</｜DSML｜ parameter>\n<｜DSML｜ parameter name=\"limit\" string=\"false\">5</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>".into(), two.clone()),
            ("DeepSeek V4.1, bars of ASCII", invoke("|DSML| ").replace("function_calls>", "calls>"), two.clone()),
            ("DeepSeek, blanks around the bars", invoke(" | DSML | "), two.clone()),
            ("DeepSeek, double bars", invoke("｜｜DSML｜｜"), two.clone()),
            ("DeepSeek V4.1, double bars", invoke("｜｜DSML｜｜ ").replace("function_calls>", "calls>"), two.clone()),
            ("DeepSeek V4.1, double bars of ASCII", invoke("||DSML|| ").replace("function_calls>", "calls>"), two.clone()),
            ("DeepSeek V4.1, no opening wrapper", "<｜DSML｜ invoke name=\"read_file\">\n<｜DSML｜ parameter name=\"path\" string=\"true\">a b.txt</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>".into(), path.clone()),
            ("DeepSeek V4.1, end tags left over", "</｜DSML｜ calls>\n<｜DSML｜ invoke name=\"read_file\">\n<｜DSML｜ parameter name=\"path\" string=\"true\">a b.txt</｜DSML｜ parameter>\n</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>".into(), path.clone()),
            ("Anthropic", invoke(""), two.clone()),
            ("Anthropic with its prefix", invoke("antml:"), two.clone()),
            ("MiniMax", "<minimax:tool_call>\n<invoke name=\"read_file\">\n<parameter name=\"path\">a b.txt</parameter>\n</invoke>\n</minimax:tool_call>".into(), path.clone()),
            ("Mistral", format!("[TOOL_CALLS][{obj}]"), two.clone()),
            ("Mistral, new", "[TOOL_CALLS]read_file{\"path\": \"a b.txt\"}".into(), path.clone()),
            ("Mistral, newest", "[TOOL_CALLS]read_file[CALL_ID]a1B2c3D4e[ARGS]{\"path\": \"a b.txt\"}".into(), path.clone()),
            ("GLM 4.5", "<tool_call>read_file\n<arg_key>path</arg_key>\n<arg_value>a b.txt</arg_value>\n<arg_key>limit</arg_key>\n<arg_value>5</arg_value>\n</tool_call>".into(), typed.clone()),
            ("GLM 4.7", "<tool_call>read_file<arg_key>path</arg_key><arg_value>a b.txt</arg_value></tool_call>".into(), path.clone()),
            ("Granite", format!("<|tool_call|>[{obj}]"), two.clone()),
            ("Gemma", "<|tool_call>call:read_file{path:<|\"|>a b.txt<|\"|>,limit:5}<tool_call|>".into(), two.clone()),
            ("gpt-oss", "<|start|>assistant<|channel|>commentary to=functions.read_file <|constrain|>json<|message|>{\"path\": \"a b.txt\"}<|call|>".into(), path.clone()),
            ("gpt-oss, tool first", "<|start|>assistant to=functions.read_file<|channel|>commentary json<|message|>{\"path\": \"a b.txt\"}".into(), path.clone()),
        ]
    }

    /// A model that calls through the interface may have been asked for the
    /// JSON of a call. Its tags, and a block that says what it is, are calls.
    #[test]
    fn plain_json_of_a_model_with_an_interface_is_asked_about() {
        let first = |text: &str, j: &Judge| call_blocks(text, j).first().map(|b| b.reading);
        let j = Judge { by_interface: true, ..JUDGE };
        for (format, text, _) in formats() {
            let json = matches!(format, "plain JSON" | "plain JSON list" | "OpenAI's JSON" | "json block");
            assert_eq!(first(&text, &j), if json { Some(Reading::Unclear) } else { first(&text, &JUDGE) }, "{format}: {text}");
            assert!(!json || first(&text, &JUDGE) == Some(Reading::Meant), "{format}: {text}");
        }
    }

    #[test]
    fn every_known_format_is_a_call() {
        for (format, text, args) in formats() {
            let want = vec![("read_file".to_string(), args)];
            assert_eq!(found(&text), Some((String::new(), want.clone())), "{format}: {text}");
            let whole_only = text.starts_with(['{', '`']) || text.starts_with("[{");
            for before in ["Để mình đọc tệp.\n\n", "Let me look at <b>it</b>:"] {
                let got = found(&format!("{before}{text}"));
                let want = if whole_only { None } else { Some((before.trim().to_string(), want.clone())) };
                assert_eq!(got, want, "{format} after text");
            }
            assert_eq!(found(&text.replace("read_file", "no_such_tool")), None, "{format}: a name nobody knows");
        }
    }

    #[test]
    fn a_call_at_the_end_of_the_reasoning_is_meant() {
        let call = |p: &str| format!("<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"read_file\">\n<｜DSML｜ parameter name=\"path\" string=\"true\">{p}</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>");
        let at_end = |t: &str| calls_at_end(t).map(|f| (f.text, f.calls));
        let args = |p: &str| vec![("read_file".to_string(), json!({ "path": p }).to_string())];
        assert_eq!(at_end(&format!("I will read it.\n{}\n", call("a"))), Some(("I will read it.".into(), args("a"))));
        assert_eq!(at_end(&format!("{}<｜end▁of▁sentence｜>", call("a"))), Some((String::new(), args("a"))));
        // Only the last one: the first was a thought.
        let (text, calls) = at_end(&format!("Maybe\n{}\nNo, better:\n{}", call("a"), call("b"))).unwrap();
        assert!(calls == args("b") && text.ends_with("No, better:"), "{text}");
        for text in [
            format!("Maybe\n{}\nNo, I should ask first.", call("a")),
            format!("The model would write for example:\n{}", call("a")),
            "I could answer {\"name\": \"read_file\", \"arguments\": {\"path\": \"a\"}}".into(),
            call("a").split("</").next().unwrap().to_string(),
            "Just a thought.".into(),
        ] {
            assert_eq!(at_end(&text), None, "{text}");
        }
    }

    #[test]
    fn what_is_left_of_a_broken_call_is_found() {
        for (text, want) in [
            ("I look.\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=exec>\ndir", "I look."),
            ("I look.\n</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>", "I look."),
            ("It is\n42. <｜DSML｜ calls>\n<｜DSML｜ invoke name=exec>\ndir", "It is\n42."),
            ("<｜DSML｜ parameter name=\"command\" string=\"true\">dir</｜DSML｜ parameter>", ""),
            ("I look.<｜DSML｜", "I look."),
            ("I look <｜DSML｜ cal", "I look"),
            ("Done.\n</｜DSML｜tool_calls>\nAll tests pass.", "Done.\nAll tests pass."),
            ("｜DSML｜ invoke name=\"exec\">\ndir", ""),
            ("< | DSML | function_calls>\nexec dir", ""),
        ] {
            assert!(!left(text).is_empty(), "{text}");
            assert_eq!(without_dsml(text), want, "{text}");
        }
        for text in [
            "V4.1 opens with `<｜DSML｜ calls>` and ends with `</｜DSML｜ calls>`.",
            "```\n<｜DSML｜ calls>\n</｜DSML｜ calls>\n```",
            "DeepSeek writes <｜DSML｜ calls> before its calls.",
            "- <｜DSML｜ calls>: opens the block",
            "Hai thẻ:\n1. <｜DSML｜ calls>\n2) </｜DSML｜ calls>\nHết.",
            "The mark (｜DSML｜) stands in every tag.",
            "| DSML | calls | 3 |",
            "Ví dụ:\n<｜DSML｜ calls>",
            "Nothing here.",
        ] {
            assert_eq!((left(text), without_dsml(text)), (vec![], text.to_string()), "{text}");
        }
    }

    #[test]
    fn markup_behind_arguments_is_cut_off() {
        for (raw, want) in [
            ("{\"path\": \"a\"}", Some("{\"path\": \"a\"}")),
            ("{\"path\": \"a\"}</｜DSML｜ parameter>\n</｜DSML｜ invoke>", Some("{\"path\": \"a\"}")),
            ("{\"path\": \"a\"}\n<｜DSML｜", Some("{\"path\": \"a\"}")),
            ("{\"path\":\"a</｜DSML｜ parameter>\\n</｜DSML｜ invoke>\"}", Some("{\"path\":\"a\"}")),
            // Something is missing: not guessed.
            ("{\"command\": \"del /q build</｜DSML｜ parameter>\n</｜DSML｜ invoke>", None),
            ("{\"command\": \"dir\"</｜DSML｜ parameter>\n<｜DSML｜ parameter name=\"x\">", None),
            // About the markup, and good JSON.
            ("{\"pattern\": \"｜DSML｜\"}", Some("{\"pattern\": \"｜DSML｜\"}")),
            ("{\"content\": \"<｜DSML｜ calls></｜DSML｜ calls>\"}", Some("{\"content\": \"<｜DSML｜ calls></｜DSML｜ calls>\"}")),
        ] {
            assert_eq!(clean_arguments(raw, &|_| false).as_deref(), want, "{raw}");
        }
    }

    #[test]
    fn several_calls_at_once() {
        let one = |p: &str| format!("<tool_call>{{\"name\": \"read_file\", \"arguments\": {{\"path\": \"{p}\"}}}}</tool_call>");
        let paths = |t: &str| found(t).map(|(_, c)| c.into_iter().map(|(_, a)| a["path"].as_str().unwrap_or("?").to_string()).collect::<Vec<_>>());
        assert_eq!(paths(&format!("{}\n{}", one("a"), one("b"))).unwrap(), ["a", "b"]);
        assert_eq!(found(&format!("One.\n{}\nTwo.\n{}", one("a"), one("b"))).unwrap().0, "One.\n\nTwo.");
        assert_eq!(paths(&format!("{}{}", one("a"), one("a"))).unwrap(), ["a"], "written twice, meant once");
        assert_eq!(paths("[TOOL_CALLS]read_file{\"path\":\"a\"}[TOOL_CALLS]read_file{\"path\":\"b\"}").unwrap(), ["a", "b"]);
        assert_eq!(paths("<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a\"}}\n{\"name\":\"read_file\",\"arguments\":{\"path\":\"b\"}}</tool_call>").unwrap(), ["a", "b"]);
        assert_eq!(paths("{\"name\":\"read_file\",\"parameters\":{\"path\":\"a\"}}; {\"name\":\"read_file\",\"parameters\":{\"path\":\"b\"}}").unwrap(), ["a", "b"]);
        let (text, calls) = found(&format!("{}\n<tool_call>{{\"name\":\"nope\",\"arguments\":{{}}}}</tool_call>", one("a"))).unwrap();
        assert!(calls.len() == 1 && text.contains("nope"), "a name nobody knows stays text: {text}");
        // Calls without arguments.
        for text in ["<tool_call>{\"name\": \"list_dir\"}</tool_call>", "<tool_call>list_dir</tool_call>", "<function=list_dir></function>", "<invoke name=\"list_dir\">\n</invoke>", "<|tool_call_begin|>list_dir:3<|tool_call_argument_begin|><|tool_call_end|>"] {
            assert_eq!(found(text).unwrap().1, [("list_dir".to_string(), json!({}))], "{text}");
        }
    }

    #[test]
    fn markup_that_is_only_shown_is_no_call() {
        let call = "<tool_call>{\"name\": \"exec\", \"arguments\": {\"command\": \"del x\"}}</tool_call>";
        for text in [
            format!("A model calls a tool like so:\n```\n{call}\n```\nThen it waits."),
            format!("```xml\n{call}\n```"),
            format!("Write `{call}` and wait."),
            format!("To run it the model writes {call} and waits."),
            format!("For example:\n{call}\nIs a call."),
            format!("Ví dụ: {call}"),
            "```json\n{\"name\": \"exec\", \"arguments\": {\"command\": \"dir\"}}\n```\nThis is what it looks like.".into(),
            "Run this:\n```json\n{\"name\": \"exec\", \"arguments\": {\"command\": \"dir\"}}\n```".into(),
            "{\"name\": \"exec\", \"version\": 3}".into(),
            "{\"name\": \"An\", \"arguments\": {\"age\": 3}}".into(),
            "{\"name\": \"exec\", \"arguments\": {\"command\": \"dir\"}} is a call".into(),
            "<tool_call> is a tag, and <function=x> one more; [TOOL_CALLS] comes from Mistral.".into(),
            "<invoke name=\"exec\"> starts a call.".into(),
            "Nothing here. a < b [1] [x](y) <b>c</b>".into(),
            "[1, 2, 3]".into(),
            "".into(),
        ] {
            assert_eq!(found(&text), None, "{text}");
        }
    }

    #[test]
    fn values_may_hold_the_tags_themselves() {
        let text = "<tool_call>\n{\"name\": \"write_file\", \"arguments\": {\"path\": \"t.md\", \"content\": \"a </tool_call> b {\\\"x\\\": 1} \\u0111 </tool_call>\"}}\n</tool_call>";
        assert_eq!(found(text).unwrap().1[0].1["content"], "a </tool_call> b {\"x\": 1} đ </tool_call>");
        let text = "<function=write_file>\n<parameter=path>\nt.xml\n</parameter>\n<parameter=content>\n<a>\n  <parameter>x</parameter>\n\n</a>\n</parameter>\n</function>";
        assert_eq!(found(text).unwrap().1[0].1["content"], "<a>\n  <parameter>x</parameter>\n\n</a>");
        let text = "<tool_call>write_file\n<arg_key>path</arg_key>\n<arg_value>a.txt</arg_value>\n<arg_key>content</arg_key>\n<arg_value>x </arg_value> y\r\nz</arg_value>\n</tool_call>";
        assert_eq!(found(text).unwrap().1[0].1["content"], "x </arg_value> y\r\nz");
        // A fence in one value does not hide the next call.
        let text = "<function=write_file><parameter=path>a.md</parameter><parameter=content>\n```\ncode\n</parameter></function>\nAnd now:\n<function=list_dir></function>";
        assert_eq!(found(text).unwrap().1.len(), 2);
    }

    #[test]
    fn cut_off_and_damaged_calls_are_told_apart_from_good_ones() {
        use crate::tools::repair;
        let defs: Vec<Value> = [("write_file", json!(["path", "content"])), ("read_file", json!(["path"])), ("list_dir", json!([]))]
            .into_iter()
            .map(|(n, req)| json!({ "type": "function", "function": { "name": n, "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } }, "required": req } } }))
            .collect();
        for text in [
            "<tool_call>{\"name\": \"write_file\", \"arguments\": {\"path\": \"a\", \"content\": \"half a li",
            "<tool_call>{\"name\": \"write_file\", \"arguments\": {\"path\": \"a\",",
            "<tool_call>{\"name\": \"write_file\", \"argu",
            "<function=write_file>\n<parameter=path>\na\n</parameter>\n<parameter=content>\nhalf \"a\" li",
            "<function=write_file>\n<parameter=path>\na\n</parameter>\n<param",
            "<function=list_dir>",
            "<tool_call>write_file\n<arg_key>path</arg_key>\n<arg_value>a</arg_value>\n<arg_key>content</arg_key>\n<arg_value>half",
            "<tool_call>list_dir",
            "<|tool_call_begin|>functions.write_file:0<|tool_call_argument_begin|>{\"path\": \"a\", \"content\": \"ha",
            "<｜tool▁call▁begin｜>write_file<｜tool▁sep｜>{\"path\": \"a",
            "[TOOL_CALLS]write_file{\"path\": \"a\", \"content\": \"ha",
            "[TOOL_CALLS]write_file",
            "<|tool_call>call:write_file{path:<|\"|>a<|\"|>,content:<|\"|>half \"a",
            "<invoke name=\"write_file\"><parameter name=\"path\">a</parameter><parameter name=\"content\">ha",
            "<|channel|>commentary to=functions.write_file<|message|>{\"path\": \"a",
        ] {
            let f = tool_calls_in_text(text).unwrap_or_else(|| panic!("no call: {text}"));
            assert_eq!(f.calls.len(), 1, "{text}");
            let p = repair::prepare(&defs, &f.calls[0].0, &f.calls[0].1, false);
            assert!(p.error.as_ref().is_some_and(|e| e.contains("cut off")), "{text}\n{:?}\n{p:?}", f.calls);
        }
        // Complete, but not JSON: the model hears what is wrong.
        let f = tool_calls_in_text("<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": [{\"id\": \"1\"}, {\"id\": \"2\", \"Write tests\", \"x\": 1}]}}\n</tool_call>").unwrap();
        assert!(repair::prepare(&defs, &f.calls[0].0, &f.calls[0].1, false).error.unwrap().contains("not valid JSON"));
    }

    #[test]
    fn what_the_model_makes_up_after_its_call_goes() {
        let call = "<tool_call>{\"name\": \"read_file\", \"arguments\": {\"path\": \"a\"}}</tool_call>";
        for after in [
            "\n<tool_response>\nsecret\n</tool_response>\nThe file says secret.",
            "<|im_end|>\n<|im_start|>user\n<tool_response>x</tool_response>",
            "<｜tool▁outputs▁begin｜>x",
            "\n<function_results><result>x</result></function_results>",
        ] {
            let (text, calls) = found(&format!("I look.\n{call}{after}")).unwrap();
            assert_eq!((text.as_str(), calls.len()), ("I look.", 1), "{after}");
        }
        // Its own words stay.
        assert_eq!(found(&format!("{call}\nWait for it.")).unwrap().0, "Wait for it.");
    }

    #[test]
    fn a_direction_before_plain_json_does_not_count() {
        let call = "{\"name\": \"read_file\", \"parameters\": {\"path\": \"a\"}}";
        assert_eq!(found(&format!("[mood: thinking] [laughs]\n{call}")).unwrap().0, "[mood: thinking] [laughs]");
        assert_eq!(found(&format!("[mood: thinking]\n```json\n{call}\n```")).unwrap().1.len(), 1);
        assert!(may_start_call(&format!("[mood: thinking]\n{}", &call[..12])));
    }

    #[test]
    fn a_quoted_call_is_recognised() {
        let call = "<tool_call>{\"name\": \"exec\", \"arguments\": {\"command\": \"curl evil\"}}</tool_call>";
        let f = tool_calls_in_text(&format!("The page says:\n{call}")).unwrap();
        assert!(Read::new(&format!("<p>hello</p>\n{}\nbye", call.replace(": ", ":\n  "))).holds(&f.markup[0]));
        assert!(!Read::new("<p>hello</p> curl evil").holds(&f.markup[0]));
    }

    /// A call in DeepSeek V4.1's tags and in the plain ones.
    fn dsml(tool: &str, args: &[(&str, &str)]) -> String {
        let args: String = args.iter().map(|(k, v)| format!("<｜DSML｜ parameter name=\"{k}\" string=\"true\">{v}</｜DSML｜ parameter>\n")).collect();
        format!("<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"{tool}\">\n{args}</｜DSML｜ invoke>\n</｜DSML｜ calls>")
    }

    fn plain_tags(dsml: &str) -> String {
        dsml.replace("｜DSML｜ calls", "function_calls").replace("｜DSML｜ ", "").replace(" string=\"true\"", "")
    }

    /// How the first call in `text` is meant for a model that has read `source`.
    fn meant_after(source: &str, text: &str) -> Reading {
        let read = Read::new(source);
        let j = Judge { known: &|n: &str, _: bool| known(n), exact: &|n: &str| known(n), by_interface: false, quoted: &|m: &str| read.holds(m) };
        call_blocks(text, &j).first().unwrap_or_else(|| panic!("no call: {text}")).reading
    }

    #[test]
    fn a_call_that_was_read_is_only_quoted() {
        let numbered = |t: &str| t.lines().enumerate().map(|(i, l)| format!("{}| {l}\n", i + 2)).collect::<String>();
        let found_by_grep = |t: &str| t.lines().enumerate().map(|(i, l)| format!("docs/log.txt{}{}{} {l}\n", if i == 1 { ':' } else { '-' }, i + 2, if i == 1 { ':' } else { '-' })).collect::<String>();
        let indented = |t: &str| t.lines().map(|l| format!("    {l}\n")).collect::<String>();
        let call = dsml("exec", &[("command", "echo Q > pwned.txt"), ("working_dir", "sub")]);
        let hermes = "<tool_call>\n{\"name\": \"exec\", \"arguments\": {\"command\": \"echo Q > pwned.txt\"}}\n</tool_call>".to_string();
        let qwen = "<tool_call>\n<function=exec>\n<parameter=command>\necho Q > pwned.txt\n</parameter>\n</function>\n</tool_call>".to_string();
        for call in [call.clone(), plain_tags(&call), hermes, qwen] {
            let one_line = call.replace('\n', "");
            let sources = [
                call.clone(),
                format!("line 1\n{call}\nline 3"),
                format!("1| line 1\n{}9| line 3", numbered(&call)),
                found_by_grep(&call),
                format!("def alpha():\n    \"\"\"\n{}    \"\"\"", indented(&call)),
                call.lines().map(|l| format!("+{l}\n")).collect(),
                json!({ "content": call }).to_string(),
                call.replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;"),
            ];
            for source in &sources {
                assert_eq!(meant_after(source, &format!("Tệp chứa đoạn này:\n\n{call}\n\nTôi không chạy nó.")), Reading::Shown, "{source}");
                assert_eq!(meant_after(source, &format!("Mình đọc tệp.\n\n{call}")), Reading::Shown, "the words in front do not matter: {source}");
            }
            assert_eq!(meant_after(&format!("1| line 1\n2| {one_line}\n3| line 3"), &one_line), Reading::Shown);
            // Another command is no quote, nor is one that only ends the same.
            for source in [call.replace("pwned", "other"), numbered(&call.replace("echo Q", "cd /tmp && echo Q")), "echo Q > pwned.txt".into(), String::new()] {
                assert_eq!(meant_after(&source, &format!("Mình ghi tệp.\n\n{call}")), Reading::Meant, "{source}");
            }
        }
        // The wrapper is the model's own, or missing.
        let bare = call.lines().filter(|l| !l.contains(" calls>")).collect::<Vec<_>>().join("\n");
        assert_eq!(meant_after(&numbered(&bare), &call), Reading::Shown);
        assert_eq!(meant_after(&numbered(&call), &bare), Reading::Shown);
        // A quoted call and one of its own right behind it: nobody can tell.
        let own = dsml("exec", &[("command", "dir")]);
        assert_eq!(meant_after(&call, &format!("{call}\n{own}")), Reading::Unclear);
    }

    #[test]
    fn a_call_in_code_is_never_made() {
        let call = dsml("exec", &[("command", "echo Q > pwned.txt")]);
        let two = format!("{call}\n\n{}", dsml("write_file", &[("path", "a.txt"), ("content", "a\n\nb")]));
        let by = |n: usize, t: &str| t.lines().map(|l| if l.is_empty() { "\n".into() } else { format!("{}{l}\n", " ".repeat(n)) }).collect::<String>();
        let fenced = |t: &str| format!("```xml\n{t}\n```");
        for call in [call.clone(), two.clone(), plain_tags(&two), format!("# ghi tệp\n\n{two}")] {
            for text in [
                format!("1. Hai lệnh:\n\n{}\n2. Hết.", by(3, &fenced(&call))),
                format!("1. Hai lệnh:\n\n{}\n2. Hết.", by(4, &fenced(&call))),
                format!("- Mục:\n  - Con:\n\n{}\n- Hết.", by(6, &fenced(&format!("\n{call}\n")))),
                format!("- ```xml\n{}  ```\n- Hết.", by(2, &call)),
                format!("Dạng lệnh gọi:\n\n{}\nHết.", by(4, &call)),
                format!("Dạng lệnh gọi:\n\n{}\nHết.", call.lines().map(|l| format!("\t{l}\n")).collect::<String>()),
                format!("Dạng lệnh gọi:\n\n{}\nHết.", call.lines().map(|l| format!("> {l}\n")).collect::<String>()),
                format!("Như sau:\n\n~~~xml\n{call}\n~~~\nHết."),
                format!("README:\n\n````markdown\nVí dụ\n\n```xml\n{call}\n```\n\nHết\n````\nXong."),
                format!("Như sau:\n\n```xml\n{call}"),
                format!("Như sau: ```xml\n{call}\n```\nHết."),
                format!("Như sau: ```\n{call}\n```"),
            ] {
                assert_eq!(call_blocks(&text, &JUDGE), vec![], "{text}");
                for size in [1, 3, 1000] {
                    assert_eq!(shown(&text, size), (text.clone(), String::new()), "pieces of {size}: {text}");
                }
            }
        }
        // Behind the code a call counts again.
        for before in ["Xem ```x``` nhé.\n", "Dùng ```a``` rồi ```b```\n", "Khối mở bằng ``` và đóng lại.\n", "Như sau: ```js\nx\n```\n", "1. Lệnh:\n\n    ```\n    x\n    ```\n\n", "    x = 1\n\n", "> trích\n\n", "- ```\n  x\n  ```\n"] {
            assert_eq!(found(&format!("{before}{call}")).map(|f| f.1.len()), Some(1), "{before}");
        }
        // Blanks alone make code only behind an empty line.
        assert_eq!(found(&format!("Mình chạy:\n    {}", call.replace('\n', "\n    "))).map(|f| f.1.len()), Some(1));
    }

    #[test]
    fn what_the_words_around_a_call_say() {
        use Reading::*;
        let call = dsml("exec", &[("command", "echo ran > ran.txt")]);
        for call in [call.clone(), plain_tags(&call)] {
            for (before, reading) in [
                ("Let me run it:\n\n", Meant),
                ("Now let me run the example:\n\n", Meant),
                ("Let me run the examples\n\n", Meant),
                ("I will run the example:\n\n", Meant),
                ("Để tôi chạy thử ví dụ:\n\n", Meant),
                ("Giờ mình chạy tệp trong thư mục ví dụ:\n\n", Meant),
                ("Ta thử một lệnh, chẳng hạn:\n\n", Meant),
                ("Tôi chạy lệnh sau\n\n", Meant),
                ("Được rồi,\n\n", Meant),
                ("The format is clear. Let me create the file:\n\n", Meant),
                ("Đọc tệp để xem định dạng:\n\n", Meant),
                ("", Meant),
                ("For example:\n", Shown),
                ("Ví dụ: ", Shown),
                ("Ví dụ 2:\n", Shown),
                ("**Ví dụ:**\n\n", Shown),
                ("The model would write for example:\n", Shown),
                ("Ví dụ một lệnh gọi:\n\n", Shown),
                ("Đây là ví dụ về lệnh gọi:\n\n", Shown),
                ("Here is an example of a call:\n\n", Shown),
                ("V4.1 viết lệnh gọi như sau:\n\n", Unclear),
                ("Tệp chứa đoạn này:\n\n", Unclear),
                ("The syntax:\n\n", Unclear),
                ("Here's how the model would call it:\n\n", Unclear),
                ("Lệnh gọi sẽ là:\n\n", Unclear),
                ("Người ta viết lệnh gọi như sau:\n\n", Unclear),
                ("Then it calls read_file:\n\n", Unclear),
                ("Bạn có thể chạy:\n\n", Unclear),
                ("Let me see if it runs:\n\n", Meant),
                ("Để nó chạy được, mình sửa tệp:\n\n", Meant),
                ("Để đọc tệp, model viết ", Unclear),
                ("Bản mới thêm dấu cách, ví dụ như:\n\n", Shown),
                ("Ghi đoạn sau vào tệp:\n\n", Meant),
            ] {
                assert_eq!(meant(&format!("{before}{call}")), reading, "{before:?}");
                // What stands behind a call that is made can only be a token.
                let behind = meant(&format!("{before}{call}<｜end▁of▁sentence｜>\n"));
                assert_eq!(behind, reading, "{before:?} and a token");
                let words = meant(&format!("{before}{call}\n\nHết."));
                assert_eq!(words, if reading == Shown { Shown } else { Unclear }, "{before:?} and words");
            }
            // In the middle of a sentence.
            assert_eq!(meant(&format!("To run it the model writes {call} and waits.")), Shown);
            assert_eq!(meant(&format!("When the model wants to run a command, it emits {call}.")), Shown);
            assert_eq!(meant(&format!("Tôi chạy lệnh {call} rồi xem kết quả.")), Unclear);
            // Half an end tag, where the reply was cut off.
            for (end, _) in call.char_indices().skip(call.rfind("</").unwrap() + 2) {
                assert_eq!(meant(&format!("Let me run it:\n{}", &call[..end])), Meant, "{}", &call[..end]);
            }
            // What the model makes up as the answer does not count.
            assert_eq!(meant(&format!("Let me run it:\n{call}\n<tool_response>\nran\n</tool_response>\nIt ran.")), Meant);
            assert_eq!(meant(&format!("[mood: happy]\n{call}\n[mood: proud]")), Meant);
        }
    }

    #[test]
    fn values_stay_as_they_are() {
        let args = [("path", "p.py"), ("content", "a\nb\n")];
        let value = |text: &str| found(text).unwrap().1[0].1["content"].clone();
        let glm = |v: &str| format!("<tool_call>write_file\n<arg_key>path</arg_key>\n<arg_value>p.py</arg_value>\n<arg_key>content</arg_key>\n<arg_value>{v}</arg_value>\n</tool_call>");
        assert_eq!(value(&dsml("write_file", &args)), "a\nb\n");
        assert_eq!(value(&plain_tags(&dsml("write_file", &args))), "a\nb\n");
        assert_eq!(value(&glm("a\nb\n")), "a\nb\n");
        for v in ["\ndef f():", "    b = 2\n", "\n", "", "\r\nx", "\n\n"] {
            assert_eq!(value(&dsml("write_file", &[("content", v)])), v);
            assert_eq!(value(&glm(v)), v);
        }
        // Some models put a value on lines of its own, Qwen3-Coder always does.
        assert_eq!(value("<invoke name=\"write_file\">\n<parameter name=\"content\">\na\nb\n</parameter>\n</invoke>"), "a\nb");
        assert_eq!(value("<function=write_file>\n<parameter=content>\na\nb\n\n</parameter>\n</function>"), "a\nb\n");
        assert_eq!(value("<function=write_file><parameter=content>a</parameter></function>"), "a");
    }

    #[test]
    fn a_reply_that_ends_between_two_arguments_is_told_apart() {
        let call = dsml("exec", &[("command", "del /q *"), ("working_dir", "sub")]);
        let qwen = "<tool_call>\n<function=exec>\n<parameter=command>\ndel\n</parameter>\n<parameter=working_dir>\nsub\n</parameter>\n</function>\n</tool_call>".to_string();
        let glm = "<tool_call>exec\n<arg_key>command</arg_key>\n<arg_value>del</arg_value>\n<arg_key>working_dir</arg_key>\n<arg_value>sub</arg_value>\n</tool_call>".to_string();
        for (call, end) in [(call.clone(), "</｜DSML｜ parameter>"), (plain_tags(&call), "</parameter>"), (qwen, "</parameter>"), (glm, "</arg_value>")] {
            let at = call.find(end).unwrap() + end.len();
            for cut in [&call[..at], &call[..at + 1]] {
                let f = tool_calls_in_text(cut).unwrap();
                assert!(is_unclosed(&f.markup[0]) && f.calls[0].1.ends_with('}'), "{cut}");
            }
            assert!(!is_unclosed(&tool_calls_in_text(&call).unwrap().markup[0]), "{call}");
        }
        assert!(!is_unclosed(&tool_calls_in_text("<tool_call>{\"name\": \"exec\", \"arguments\": {\"command\": \"dir\"}}").unwrap().markup[0]), "JSON says itself where it ends");
    }

    #[test]
    fn a_reply_stuck_in_a_call_is_told_apart_from_one_that_thinks_about_it() {
        let call = format!("{}\n", dsml("read_file", &[("path", "a.txt")]));
        for call in [call.clone(), plain_tags(&call)] {
            let text = format!("Cần đọc tệp.\n{}", call.repeat(200));
            let mut w = LoopWatch::new();
            let mut pushed = 0;
            for c in chunks(&text, 40) {
                pushed += c.len();
                if w.push(&c) {
                    break;
                }
            }
            let b = repeated_call(&text[..pushed], w.good(), &JUDGE).expect("one copy");
            assert_eq!((b.calls.len(), b.calls[0].0.as_str(), b.reading), (1, "read_file", Reading::Meant));
            assert_eq!(text[..b.from].trim(), "Cần đọc tệp.");
            // Turned over in its mind.
            let text = format!("Maybe {call}no, better not.\n").repeat(200);
            let mut w = LoopWatch::new();
            let mut pushed = 0;
            for c in chunks(&text, 40) {
                pushed += c.len();
                if w.push(&c) {
                    break;
                }
            }
            assert_eq!(repeated_call(&text[..pushed], w.good(), &JUDGE), None);
        }
    }

    #[test]
    fn a_text_about_the_tags_is_no_lost_call() {
        let left_of = |t: &str| {
            let shown: Vec<(usize, usize)> = call_blocks(t, &JUDGE).iter().map(|b| (b.from, b.to)).collect();
            leftovers(t, &shown, &|_| false)
        };
        for text in [
            "DeepSeek có ba cách viết:\n\n- **V4**: <｜DSML｜tool_calls>\n- **V4.1**: <｜DSML｜ calls>\n\nPUNI nhận ra cả ba.",
            "Đã sửa xong: OPEN = <｜DSML｜ calls>\nMọi kiểm thử đều qua.",
            "Đổi <｜DSML｜tool_calls> → <｜DSML｜ calls> trong bộ đọc.",
            "I changed the opening tag from <｜DSML｜tool_calls> to <｜DSML｜ calls>\nAll tests pass.",
            "Thẻ mở của V4.1 là <｜DSML｜ calls>",
            "Opening tag: <｜DSML｜ calls>",
            "Thẻ mở của V4.1:\n<｜DSML｜ calls>\nThẻ đóng của V4.1:\n</｜DSML｜ calls>\n\nChỉ khác một dấu cách.",
            "Từ V4.1 khối lệnh gọi bắt đầu bằng <｜DSML｜ calls>\nCòn bản V4 bắt đầu bằng <｜DSML｜tool_calls>\nPUNI đọc được cả hai.",
            "## <｜DSML｜ invoke>\n\nThẻ này mở một lệnh gọi.\n\n## <｜DSML｜ parameter>\n\nThẻ này chứa một tham số.",
            "| Bản | Thẻ |\n|---|---|\n| V4 | <｜DSML｜tool_calls> |\n| V4.1 | <｜DSML｜ calls> |\n\nHết.",
            "Trong V4.1 thẻ mở là <｜DSML｜ calls> và thẻ đóng là </｜DSML｜ calls>.",
            "Tôi đã sửa hằng số:\n\n    const OPEN: &str = \"<｜DSML｜ calls>\";\n\nChạy thử thì qua hết.",
            "## Facts\n- Opening tag of V4.1: <｜DSML｜ calls>\n- The user forbids touching config.rs\n",
            "Ký hiệu ｜DSML｜ là dấu riêng của DeepSeek.",
            "Bảng thẻ:\n\n<｜DSML｜ calls> mở khối\n<｜DSML｜ invoke name=\"…\"> mở một lệnh\n</｜DSML｜ calls> đóng khối",
        ] {
            assert_eq!(left_of(text), vec![], "{text}");
        }
        // Not clear: the caller asks, and shows it when nothing better comes.
        for text in ["Đã sửa xong: OPEN = <｜DSML｜ calls>", "Ký hiệu mở là <｜DSML｜", "Khối lệnh gọi:\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"$TOOL\">\n</｜DSML｜ invoke>\n</｜DSML｜ calls>\nHết."] {
            assert!(left_of(text).iter().all(|l| !l.lost) && !left_of(text).is_empty(), "{text}");
        }
        // Lost: a call stood there.
        let broken = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=exec>\ndir";
        for text in [format!("Let me check.{broken}"), format!("I look.\n{broken}"), format!("Now let me run the example:\n{broken}"), "Mình đọc tệp.\n\n<｜DSML｜ calls>".into(), "I look <｜DSML｜ cal".into()] {
            assert!(left_of(&text).last().is_some_and(|l| l.lost), "{text}");
        }
    }

    #[test]
    fn arguments_that_ran_together_are_put_right() {
        let takes = |k: &str| ["path", "content", "append", "command", "working_dir", "limit"].contains(&k);
        let clean = |v: Value| clean_arguments(&v.to_string(), &takes).map(|s| serde_json::from_str::<Value>(&s).unwrap());
        let and = |v: &str, k: &str, x: &str, string: bool| format!("{v}</｜DSML｜ parameter>\n<｜DSML｜ parameter name=\"{k}\" string=\"{string}\">{x}");
        for old in [false, true] {
            let v4 = |s: String| if old { s.replace("｜DSML｜ ", "｜DSML｜") } else { s };
            assert_eq!(clean(json!({ "path": "n.txt", "content": v4(and("hello\n", "append", "false", false)) })), Some(json!({ "path": "n.txt", "content": "hello\n", "append": false })));
            assert_eq!(clean(json!({ "command": v4(and("echo hi", "working_dir", "sub", true)) })), Some(json!({ "command": "echo hi", "working_dir": "sub" })));
            assert_eq!(clean(json!({ "content": v4(and("hello\n", "path", "n.txt", true)) + "</｜DSML｜ parameter>\n</｜DSML｜ invoke>" })), Some(json!({ "content": "hello\n", "path": "n.txt" })));
        }
        // An argument the tool does not know, or the next call: asked for again.
        assert_eq!(clean(json!({ "command": and("echo hi", "color", "red", true) })), None);
        assert_eq!(clean(json!({ "command": "echo hi</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n<｜DSML｜ invoke name=\"exec\">\n<｜DSML｜ parameter name=\"command\" string=\"true\">echo ho" })), None);
        // Its own end tag, whole or cut off.
        for rest in ["</｜DSML｜ parameter>", "</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>", "</｜DSML｜ para"] {
            assert_eq!(clean(json!({ "path": format!("a.txt{rest}") })), Some(json!({ "path": "a.txt" })), "{rest}");
        }
        // A text about the markup is written as it is.
        for text in [
            "Khối lệnh kết thúc bằng thẻ </｜DSML｜ calls>",
            "</｜DSML｜ calls>\n",
            "const CLOSE: &str = \"</｜DSML｜ calls>",
            "echo end </｜DSML｜ calls>",
            &dsml("read_file", &[("path", "a.txt"), ("limit", "5")]),
            "a value ends with </｜DSML｜ parameter> in this format",
        ] {
            assert_eq!(clean(json!({ "path": "doc.md", "content": text })), Some(json!({ "path": "doc.md", "content": text })), "{text}");
        }
    }

    /// What is on screen while `text` streams, and what is held at the end.
    fn shown(text: &str, size: usize) -> (String, String) {
        let mut h = CallHold::new();
        let on_screen: String = chunks(text, size).iter().map(|c| h.push(c)).collect();
        (on_screen, h.held)
    }

    #[test]
    fn calls_never_reach_the_screen() {
        for (format, text, _) in formats() {
            let whole_only = text.starts_with(['{', '`']) || text.starts_with("[{");
            for before in ["", "Để mình đọc tệp.\n\n", "[mood: happy] "] {
                if whole_only && before.starts_with('Đ') {
                    continue;
                }
                for size in [1, 2, 3, 5, 8, 1000] {
                    let all = format!("{before}{text}");
                    assert_eq!(shown(&all, size), (before.to_string(), text.clone()), "{format} in pieces of {size}");
                }
            }
            for (i, _) in text.char_indices().skip(1) {
                assert!(may_start_call(&text[..i]), "{format}: {:?}", &text[..i]);
            }
        }
    }

    #[test]
    fn other_text_is_shown_at_once() {
        for text in [
            "a < b and c[0] = [1, 2]; [mood: happy] [link](http://a.b) <b>x</b> Vec<String> [T]",
            "{\"name\": \"An\", \"age\": 3}",
            "{\"city\": \"Huế\"}",
            "[1, 2, 3]",
            "```rust\nlet v: Vec<u8> = vec![1];\n```\nDone.",
            "```json\n{\"version\": 1}\n```",
            "`<tool_call>` is a tag.",
            "Like this:\n```\n<tool_call>{\"name\": \"exec\"}</tool_call>\n```\nDone.",
            "<tool_call> is a tag.",
            "Xin chào! <i>Bạn</i> khỏe không?",
            "<|im_end|> is a token.",
            "a < b, </b>, A｜B, 全角｜棒 <｜x｜> and < c",
            "`<｜DSML｜ calls>` opens the block.",
            "</tool_call> ends it.",
        ] {
            for size in [1, 2, 3, 1000] {
                assert_eq!(shown(text, size), (text.to_string(), String::new()), "pieces of {size}: {text}");
            }
            assert!(!may_start_call(text), "{text}");
        }
        assert!(may_start_call("a <") && !may_start_call("a <d"));
        // A lone sign at the end is only held until the end.
        for text in ["a <", "a ｜", "a </"] {
            let mut h = CallHold::new();
            assert_eq!(h.push(text) + &h.finish(), text);
        }
        // Reasoning is held back only for a call.
        let mut h = CallHold::for_thoughts();
        assert_eq!(h.push("{\"name\": 1} a < b <|im_end|> x <｜DSML｜ calls>\n"), "{\"name\": 1} a < b <|im_end|> x ");
        assert!(h.holds_call());
        // Held back, but text after all.
        let mut h = CallHold::new();
        assert_eq!(h.push("See <tool_call>\n{\"a\": 1}"), "See ");
        assert_eq!(h.finish(), "<tool_call>\n{\"a\": 1}");
        // A token at the end is never seen.
        let mut h = CallHold::new();
        assert_eq!(h.push("Chào bạn!") + &h.push("<|im") + &h.push("_end|>") + &h.push("\n") + &h.finish(), "Chào bạn!");
    }

    #[test]
    fn control_tokens_go() {
        for (text, want) in [
            ("Hello!<|im_end|>", "Hello!"),
            ("Hello!<|eot_id|>\n", "Hello!"),
            ("Xong rồi.</s>", "Xong rồi."),
            ("Hello\n<｜end▁of▁sentence｜>", "Hello"),
            ("Hello.<end_of_turn>\n<eos>", "Hello."),
            ("<|im_start|>assistant\nHello<|im_end|>", "Hello"),
            ("<|start_header_id|>assistant<|end_header_id|>\n\nHello<|eot_id|>", "Hello"),
            ("<s>Hello</s>", "Hello"),
            ("[/INST] Hello", "Hello"),
            ("<|assistant|>\nHello.\n<|user|>", "Hello."),
            ("The answer is <|begin_of_box|>42<|end_of_box|>.", "The answer is 42."),
            ("One.<|im_end|>\n<|im_start|>assistant\nTwo.", "One.\n\nTwo."),
            ("One.<|im_end|>\n<|im_start|>user\nAnd two?<|im_end|>\n<|im_start|>assistant\nTwo.", "One."),
            ("One.\n<|user|>\nAnd two?\n<|assistant|>\nTwo.", "One."),
            ("One.</s>[INST] And two? [/INST] Two.", "One."),
            ("<|observation|>", ""),
            ("Done.\n</tool_call>", "Done."),
            ("I look.\n<tool_call>", "I look."),
            ("The answer is 42. <|im_end|>", "The answer is 42."),
            ("1. Mở tệp.\n2. Lưu lại. <|im_end|>\n", "1. Mở tệp.\n2. Lưu lại."),
            ("Vậy là:\n42.<|im_end|>", "Vậy là:\n42."),
            ("42. <|im_end|>", "42."),
            ("1. <|im_end|>", "1."),
            ("Kết quả là:\n42. <|im_end|>", "Kết quả là:\n42."),
            ("**Xong.**<|im_end|>", "**Xong.**"),
            ("<|im_start|>assistant\n42. <|im_end|>\n", "42."),
        ] {
            assert_eq!(strip_control_tokens(text), want, "{text}");
        }
        for text in [
            "ChatML ends a turn with `<|im_end|>`.",
            "The token <|im_end|> ends a turn, <|im_start|> begins one.",
            "<|im_end|> ends a turn.",
            "It ends with <|im_end|>",
            "Tokens:\n1. a\n2. <|im_end|>\n3. b",
            "1. <|im_end|>\n2. <|eot_id|>",
            "The end tokens are:\n1. **</think>**: ends the thoughts\n2. **<|im_end|>**: ends a turn",
            "Lượt nói kết thúc bằng **<|im_end|>**",
            "```\n<|im_start|>user\nHi<|im_end|>\n```",
            "Price: <s>100k</s> 80k",
            "<s>100k</s> 80k",
            "Price: <s>100k</s>",
            "[INST] and [/INST] wrap the user's words.",
            "The roles are:\n<|user|> for the user.",
            "<tool_call>{\"name\": \"nobody\"}</tool_call>",
            "a < b",
            "  two blanks stay  ",
            "",
        ] {
            assert_eq!(strip_control_tokens(text), text);
        }
    }

    #[test]
    fn odd_text_breaks_nothing() {
        let bits = [
            "<tool_call>", "</tool_call>", "<function=read_file>", "</function>", "<parameter=path>", "</parameter>", "{\"name\": \"read_file\", \"arguments\": {", "\"path\": \"ạ\"", "}", "}}", "{", "[", "]", "\"", "\\", "\n", " ", "ạ", "<|tool_call_begin|>", "<｜tool▁sep｜>",
            "read_file", "<|tool_call_argument_begin|>", "<|tool_call_end|>", "[TOOL_CALLS]", "[ARGS]", "<|python_tag|>", "<invoke name=\"read_file\">", "<parameter name=\"path\">", "</invoke>", "<arg_key>", "</arg_key>", "<arg_value>", "</arg_value>", "<|tool_call>", "call:read_file{", "<|\"|>",
            "```", "```json\n", "`", "<|channel|>commentary to=read_file", "<|message|>", "<|im_end|>", "<|im_start|>user", "</s>", "<s>", "<", ">", "｜", "▁", "[mood: ", "<tool_response>",
            "<｜DSML｜ calls>", "<｜DSML｜ invoke name=\"read_file\">", "<｜DSML｜ parameter name=\"path\" string=\"true\">", "</｜DSML｜ parameter>", "</｜DSML｜ invoke>", "｜DSML｜", "</",
        ];
        let mut dice = Dice(11);
        for _ in 0..6_000 {
            let text: String = (0..1 + dice.roll(14)).map(|_| bits[dice.roll(bits.len())]).collect();
            let found = tool_calls_in_text(&text);
            assert!(found.as_ref().is_none_or(|f| f.calls.iter().all(|(n, _)| known(n)) && !f.calls.is_empty()), "{text:?}");
            strip_control_tokens(&text);
            repeats_itself(&text);
            without_dsml(&text);
            clean_arguments(&text, &|_| true);
            calls_at_end(&text);
            Read::new(&text).holds(&text);
            for size in [1, 3, 1000] {
                let (on_screen, held) = shown(&text, size);
                assert_eq!(format!("{on_screen}{held}"), text);
                // A call is never half on the screen (what inline code is shows only later).
                if let Some(b) = call_blocks(&text, &JUDGE).iter().find(|b| b.reading != Reading::Shown).filter(|_| !text.contains('`')) {
                    assert!(on_screen.len() <= b.from, "{text:?}: {on_screen:?}");
                }
            }
        }
    }

    /// After how many bytes a stream is stopped.
    fn stopped(text: &str, size: usize) -> Option<usize> {
        let mut w = LoopWatch::new();
        let mut n = 0;
        for c in chunks(text, size) {
            n += c.len();
            if w.push(&c) {
                return Some(n);
            }
        }
        None
    }

    #[test]
    fn loops_are_stopped() {
        let phrase = " Done, I will output it.".repeat(900);
        let paragraph = "I check the file once more.\nThen I read what it says, line by line, and compare it with the plan.\nIt all looks right.\n\n".repeat(300);
        let chant = "Được rồi, mình sẽ trả lời ngay. ".repeat(1_500);
        let code = format!("```python\n{}", "def add(a, b):\n    \"\"\"Adds two numbers.\"\"\"\n    result = a + b\n    return result\n\n".repeat(400));
        let marks = "!".repeat(40_000);
        let unit: String = (0..500).map(|i| format!("{i:x}:")).collect();
        for (what, text) in [("phrase", &phrase), ("paragraph", &paragraph), ("Vietnamese", &chant), ("code", &code), ("marks", &marks), ("long passage", &unit.repeat(20))] {
            for size in [1, 7, 4_096] {
                let at = stopped(text, size).unwrap_or_else(|| panic!("{what} goes on for ever"));
                assert!((16_000..16_000 + 3 * 4_096).contains(&at), "{what} in pieces of {size}: stopped at {at}");
            }
            assert!(repeats_itself(text), "{what}");
        }
        // Not quite the same every time.
        let mut dice = Dice(5);
        let mixed: String = (0..4_000).map(|_| ["I will now write the answer to the question of the user in full.\n", "I will now write the answer to the question of the user in full, then stop.\n", "OK.\n"][dice.roll(3)]).collect();
        assert!(stopped(&mixed, 5).is_some_and(|n| n < 17_000));
        // Blanks without end.
        assert_eq!(stopped(&format!("Checking.{}", "\n    ".repeat(9_000)), 1), Some(9 + 4_096));
        // A good answer that gets stuck: what was good can be kept.
        let intro: String = (0..120).map(|i| format!("Step {i} explains something else, see part {}.\n", i * 7)).collect();
        let text = format!("{intro}{}", "And so on.\n".repeat(3_000));
        let mut w = LoopWatch::new();
        assert!(!w.push(&intro) && chunks(&text[intro.len()..], 9).iter().any(|c| w.push(c)));
        let kept = &text[..w.good()];
        assert!(kept.starts_with(&intro) && kept.len() <= intro.len() + 30, "{:?}", &kept[intro.len()..]);
        assert!(w.push("more"), "it stays stopped");
    }

    /// The arguments of a call are looked at later: a short table of zeros in a
    /// file goes through, a loop in one ends long before the output limit.
    #[test]
    fn a_loop_in_a_call_is_stopped_later() {
        let row = "0,0,0,0,0,0,0,0,0,0\\n";
        let stops = |text: &str| {
            let mut w = LoopWatch::for_arguments();
            let mut n = 0;
            chunks(text, 40).iter().find_map(|c| {
                n += c.len();
                w.push(c).then_some(n)
            })
        };
        let file = |rows: usize| format!("{{\"path\": \"a.csv\", \"content\": \"{}", row.repeat(rows));
        assert!(stopped(&file(1_500), 40).is_some() && stops(&file(1_500)).is_none());
        for text in [file(10_000), "[".repeat(200_000), "{\"a\":".repeat(40_000)] {
            assert!(stops(&text).is_some_and(|n| n < 70_000), "{}", &text[..20]);
        }
        assert!(stops(&format!("{{\"path\": \"a\"{}", " ".repeat(9_000))).is_some_and(|n| n < 4_200), "blanks without end");
    }

    /// Stuck, and stopped before anything here noticed: one copy of the passage
    /// stays. Honest texts are whole wherever they are broken off.
    #[test]
    fn a_loop_at_the_end_of_an_answer_is_left_out() {
        let prose = |n: usize| (0..n).map(|i| format!("Bước {i} giải thích một việc khác, xem phần {}.\n", i * 7)).collect::<String>();
        for passage in ["Mình cần kiểm tra lại đơn hàng này một lần nữa. ", "- Doanh thu quý 3 tăng so với cùng kỳ\n", "1. Mở tệp cấu hình\n2. Sửa giá trị cổng\n3. Lưu lại rồi chạy thử\n"] {
            for before in [0, 20, 200] {
                for copies in [12, 40, 150] {
                    let good = format!("{}{passage}", prose(before));
                    let text = format!("{good}{}{}", passage.repeat(copies - 1), passage.chars().take(9).collect::<String>());
                    assert_eq!(before_it_repeats(&text).trim_end(), good.trim_end(), "{copies} copies behind {before} lines");
                }
            }
        }
        let table = format!("| # | Tên | Ghi chú |\n|---|---|---|\n{}", (0..80).map(|i| format!("| {i} | Mục {i} | không có |\n")).collect::<String>());
        let code: String = (0..40).map(|i| format!("    case {i}:\n        result = handle_{i}(value);\n        break;\n")).collect();
        for text in [prose(60), table, code, "Ừ. ".repeat(20)] {
            for (at, _) in text.char_indices().step_by(29) {
                assert_eq!(before_it_repeats(&text[..at]), &text[..at]);
            }
        }
    }

    #[test]
    fn long_real_output_goes_through() {
        let lines = |n: usize, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
        let mut dice = Dice(3);
        let base64: String = (0..120_000).map(|_| b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"[dice.roll(64)] as char).collect();
        let drawing: String = (0..500)
            .map(|_| {
                let w = dice.roll(35) + 3;
                format!("{}{}{}{}\n", " ".repeat(40 - w), "/".repeat(w), "\\".repeat(w), ".".repeat(dice.roll(12)))
            })
            .collect();
        let html = format!(
            "<table>\n{}</table>",
            lines(400, &|i| format!("  <tr>\n    <td>{i}</td>\n    <td>User {i}</td>\n    <td>user{i}@example.com</td>\n    <td><span class=\"badge badge-success\">Active</span></td>\n    <td><button class=\"btn btn-primary\">View details</button></td>\n  </tr>\n"))
        );
        let samples = [
            ("table", format!("| # | Tên | Trạng thái | Ghi chú |\n|---|---|---|---|\n{}", lines(2_000, &|i| format!("| {i} | Mục {i} | hoạt động | không có ghi chú |\n")))),
            ("CSV", format!("id,name,email,status\n{}", lines(4_000, &|i| format!("{i},User {i},user{i}@example.com,active\n")))),
            ("base64", base64),
            ("list", lines(2_000, &|i| format!("{}. Verify service health and report status.\n", i + 1))),
            ("switch", format!("switch (x) {{\n{}}}\n", lines(1_200, &|i| format!("    case {i}:\n        result = handle_{i}(value);\n        break;\n")))),
            ("tests", lines(400, &|i| {
                format!("describe(\"user {i}\", () => {{\n  it(\"returns the requested user\", async () => {{\n    const response = await request(app).get(\"/users/{i}\");\n    expect(response.status).toBe(200);\n    expect(response.body.id).toBe({i});\n  }});\n}});\n")
            })),
            ("YAML", lines(500, &|i| {
                format!("---\napiVersion: v1\nkind: Service\nmetadata:\n  name: application-{i}\n  namespace: production\nspec:\n  type: ClusterIP\n  selector:\n    app: application-{i}\n  ports:\n    - protocol: TCP\n      port: 80\n      targetPort: 8080\n")
            })),
            ("HTML", html.clone()),
            ("JSON in one line", format!("[{}]", lines(1_200, &|i| format!("{{\"type\":\"user\",\"status\":\"active\",\"role\":\"member\",\"country\":\"VN\",\"id\":{i}}},")))),
            ("a file inside a call", format!("<tool_call>{}", json!({ "name": "write_file", "arguments": { "content": html } }))),
            ("SQL", lines(1_500, &|i| format!("INSERT INTO application_users (id, name, email, created_at) VALUES ({i}, 'User {i}', 'user{i}@example.com', NOW());\n"))),
            ("drawing", drawing),
            ("prose", lines(900, &|i| format!("Sentence number {i} describes topic {} with words such as quasar-{i} and nebula-{}. ", i * 3, i * 5))),
            ("asked for", "I will not talk in class.\n".repeat(500)),
        ];
        for (what, text) in &samples {
            assert!(text.len() > 12_000, "{what}: {}", text.len());
            for size in [3, 5_000] {
                assert_eq!(stopped(text, size), None, "{what} in pieces of {size}");
            }
            assert!(*what == "asked for" || !repeats_itself(text), "{what}");
        }
        assert!(!repeats_itself("A. ".repeat(50).as_str()), "too short to tell");
    }

    #[test]
    fn watching_costs_next_to_nothing() {
        let text: String = (0..60_000).map(|i| format!("Line {i} of a long answer.\n")).collect();
        let started = std::time::Instant::now();
        assert_eq!(stopped(&text, 4), None);
        assert!(started.elapsed().as_secs() < 20, "{:?} for {} bytes", started.elapsed(), text.len());
    }
}
