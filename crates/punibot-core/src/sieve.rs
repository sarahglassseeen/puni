//! A model's reply on its way from the stream to the screen: reasoning, tool
//! calls and template tokens written into the answer text are put where they
//! belong, and a reply that only repeats itself is noticed. The rules are in
//! [`crate::stream_text`].

use serde_json::Value;
use std::cell::OnceCell;
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};

use crate::providers::{LlmResponse, StreamChunk, ToolCall, Unclear};
use crate::stream_text::{call_at_end, call_blocks, clean_arguments, is_unclosed, leftovers, repeated_call, strip_control_tokens, take_calls, without, Block, CallHold, Judge, Leftover, LoopWatch, Part, Read, Reading, ThinkFilter};
use crate::tools::repair::{self, Parsed};

/// What a reply may hold, for [`Sieve::settle`].
pub struct Offer<'a> {
    /// The tools in the request.
    pub tools: &'a [Value],
    /// Those the turn holds back: they can be called by name as well.
    pub held: &'a [Value],
    /// The model calls through the interface (see [`Judge::by_interface`]).
    pub by_interface: bool,
    /// Only words are wanted: no call is made, and one that ends the reply goes.
    pub words_only: bool,
    /// The answer so far, when this reply is the rest of one that was cut off.
    pub so_far: &'a str,
    /// All the model has read. Asked for only when there is markup of a call.
    pub read: &'a dyn Fn() -> String,
}

impl Offer<'_> {
    /// The tool a name stands for.
    fn tool(&self, name: &str) -> Option<&Value> {
        let of = |defs: &'_ [Value]| repair::resolve_name(defs, name).and_then(|n| defs.iter().position(|d| name_of(d) == Some(n)));
        of(self.tools).map(|i| &self.tools[i]).or_else(|| of(self.held).map(|i| &self.held[i]))
    }

    /// Whether a call changes something, or may: it has to be sure then that it
    /// was meant. What only looks around here does no harm.
    fn acts(&self, name: &str, args: &str) -> bool {
        let Some(name) = self.tool(name).and_then(name_of) else { return true };
        match name {
            "read_file" | "list_dir" | "find_files" | "grep" | "code_search" | "lsp" | "git" | "skill" | "tool_search" | "search_sessions" | "read_session" => false,
            "exec" => {
                let (Parsed::Good(v) | Parsed::Mended(v)) = repair::parse_args(args) else { return true };
                let text = |k: &str| v.get(k).and_then(Value::as_str);
                !text("command").is_some_and(|c| crate::coding::approval::is_read_only_command(c, text("shell")))
            }
            _ => true,
        }
    }
}

fn name_of(def: &Value) -> Option<&str> {
    def.pointer("/function/name").and_then(Value::as_str)
}

pub struct Sieve {
    out: mpsc::UnboundedSender<StreamChunk>,
    /// Told once the reply repeats itself.
    stuck: Arc<Notify>,
    think: ThinkFilter,
    hold: CallHold,
    /// The same for the reasoning.
    thought_hold: CallHold,
    /// The answer before this reply, when it is the rest of one.
    so_far: String,
    /// The answer and the reasoning so far, as they are meant.
    text: String,
    reasoning: String,
    /// Reasoning, or only its tags, was taken out of the answer text.
    moved: bool,
    text_watch: LoopWatch,
    reasoning_watch: LoopWatch,
    looping: bool,
    /// Something reached the screen.
    pub streamed: bool,
}

impl Sieve {
    pub fn new(out: mpsc::UnboundedSender<StreamChunk>, stuck: Arc<Notify>) -> Self {
        Sieve {
            out,
            stuck,
            think: ThinkFilter::new(),
            hold: CallHold::new(),
            thought_hold: CallHold::for_thoughts(),
            so_far: String::new(),
            text: String::new(),
            reasoning: String::new(),
            moved: false,
            text_watch: LoopWatch::new(),
            reasoning_watch: LoopWatch::new(),
            looping: false,
            streamed: false,
        }
    }

    /// For the rest of an answer that was cut off behind `text`.
    pub fn behind(mut self, text: &str) -> Self {
        self.hold = CallHold::behind(text);
        self.so_far = text.to_string();
        self
    }

    fn send(&mut self, c: StreamChunk) {
        let empty = matches!(&c, StreamChunk::TextDelta(t) | StreamChunk::ReasoningDelta(t) if t.is_empty());
        if !empty {
            self.streamed |= !matches!(c, StreamChunk::Notice(_) | StreamChunk::Reset);
            let _ = self.out.send(c);
        }
    }

    fn reasoning(&mut self, t: String) {
        self.reasoning.push_str(&t);
        self.looping |= self.reasoning_watch.push(&t);
        let shown = self.thought_hold.push(&t);
        self.send(StreamChunk::ReasoningDelta(shown));
    }

    /// The answer begins: what was held back of the reasoning is no call,
    /// unless one has clearly begun there (`settle` looks at that).
    fn thoughts_end(&mut self) {
        if !self.thought_hold.holds_call() {
            let rest = self.thought_hold.finish();
            self.send(StreamChunk::ReasoningDelta(rest));
        }
    }

    fn parts(&mut self, parts: Vec<Part>) {
        for p in parts {
            match p {
                Part::Text(t) => {
                    if !t.trim().is_empty() {
                        self.thoughts_end();
                    }
                    self.text.push_str(&t);
                    self.looping |= self.text_watch.push(&t);
                    let shown = self.hold.push(&t);
                    self.send(StreamChunk::TextDelta(shown));
                }
                Part::Reasoning(t) => {
                    self.moved = true;
                    self.reasoning(t);
                }
                Part::WasReasoning(t) => {
                    self.moved = true;
                    self.text.truncate(self.text.len().saturating_sub(t.len()));
                    self.reasoning.push_str(&t);
                    (self.hold, self.text_watch) = (CallHold::new(), LoopWatch::new());
                    self.send(StreamChunk::Reset);
                    self.thought_hold = CallHold::for_thoughts();
                    let thought = self.thought_hold.push(&self.reasoning.clone());
                    self.send(StreamChunk::ReasoningDelta(thought));
                    // The reset took what stood there before this reply as well.
                    self.send(StreamChunk::TextDelta(self.so_far.clone()));
                    let shown = self.hold.push(&self.text.clone());
                    self.send(StreamChunk::TextDelta(shown));
                }
            }
        }
    }

    /// Everything the stream brings, until it ends.
    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<StreamChunk>) -> Sieve {
        // Bytes of answer text.
        let mut came = 0;
        while let Some(c) = rx.recv().await {
            match c {
                StreamChunk::TextDelta(t) => {
                    came += t.len();
                    let parts = self.think.push(&t);
                    self.parts(parts);
                }
                StreamChunk::ReasoningDelta(t) => self.reasoning(t),
                StreamChunk::Reset => {
                    let _ = self.out.send(StreamChunk::Reset);
                    self = Sieve { streamed: self.streamed, ..Sieve::new(self.out, self.stuck) };
                    came = 0;
                }
                notice => self.send(notice),
            }
            if self.looping {
                self.stuck.notify_one();
            }
        }
        let parts = self.think.finish();
        self.parts(parts);
        self.moved |= came != self.text.len();
        self
    }

    /// The reply got stuck: what it said before that. When it is stuck in a call,
    /// again and again, it is made once.
    pub fn stuck_reply(mut self, o: &Offer) -> Option<LlmResponse> {
        if !self.looping {
            return None;
        }
        let mut r = LlmResponse { finish_reason: "loop".into(), ..Default::default() };
        // Nobody says what a reply cost that was broken off: about this much.
        r.spent.completion_tokens = (crate::context::estimate_tokens(&self.text) + crate::context::estimate_tokens(&self.reasoning)) as i64;
        // What was held back is part of the loop or of nothing.
        let keep = self.text_watch.good().min(self.text.len());
        let keep = (0..=keep).rev().find(|i| self.text.is_char_boundary(*i)).unwrap_or(0);
        if !o.words_only && !o.tools.is_empty() {
            let (text, reasoning) = (std::mem::take(&mut self.text), std::mem::take(&mut self.reasoning));
            let found = with_judge(o, |j| {
                let one = |t: &str, good: usize| repeated_call(t, good, j).filter(|b| is_made(b, o)).and_then(|b| take_calls(&t[..b.to], &[b]));
                if text.trim().is_empty() { one(&reasoning, self.reasoning_watch.good()).map(|f| (f, true)) } else { one(&text, keep).map(|f| (f, false)) }
            });
            (self.text, self.reasoning) = (text, reasoning);
            if let Some((found, thought)) = found {
                (r.content, r.reasoning) = if thought { (String::new(), found.text) } else { (found.text, self.reasoning) };
                make_calls(&mut r, found.calls);
                return Some(r);
            }
        }
        self.text.truncate(keep);
        r.content = strip_control_tokens(&tidied(&self.text));
        r.reasoning = tidied(&self.reasoning);
        Some(r)
    }

    /// Puts a finished reply right. A call that is there but cannot be read makes
    /// the reply `leaked`: its markup is taken out, and nothing of it may be run.
    /// So does one that would change something and may only be shown
    /// ([`LlmResponse::unclear`]). With [`Offer::so_far`] the content of the
    /// reply is the whole answer afterwards.
    pub fn settle(mut self, r: &mut LlmResponse, o: &Offer) {
        if self.moved {
            r.reasoning = std::mem::take(&mut self.reasoning);
            r.content = std::mem::take(&mut self.text);
        }
        // A reply that was cut off is asked for again or continued (`runner`).
        let whole = !matches!(r.finish_reason.as_str(), "length" | "loop") && !r.cut;

        let mut leaked = false;
        for c in &mut r.tool_calls {
            let takes = |arg: &str| o.tool(&c.name).is_some_and(|d| d.pointer("/function/parameters/properties").and_then(|p| p.get(arg)).is_some());
            match clean_arguments(&c.arguments, &takes) {
                Some(clean) => c.arguments = clean,
                // Half a call is seen by its open brackets; this one looks complete.
                None => leaked |= whole || serde_json::from_str::<Value>(&c.arguments).is_ok(),
            }
        }
        if leaked {
            r.tool_calls.clear();
        }
        let seam = o.so_far.len();
        if seam > 0 {
            let mut all = o.so_far.to_string();
            crate::runner::join(&mut all, &r.content);
            r.content = all;
        }
        // What is not on the screen yet: the end of either text.
        let hidden = |t: &str, held: &str| t.strip_suffix(held).map_or(t.len(), str::len);
        let mut rest_from = hidden(&r.content, self.hold.held());
        let on_screen = r.content[..rest_from].to_string();
        // Together with that it makes `text`; `rest` where that was changed.
        let missing = |text: &str, rest: &str| text.strip_prefix(on_screen.as_str()).map_or_else(|| strip_control_tokens(rest), str::to_string);
        let mut thought = self.thought_hold.held().to_string();
        let mut rest = String::new();

        let may_call = !leaked && r.tool_calls.is_empty() && !o.tools.is_empty() && !o.words_only;
        let done = with_judge(o, |j| {
            // Calls in what stood there before were judged then.
            let blocks: Vec<Block> = call_blocks(&r.content, j).into_iter().filter(|b| b.to > seam).collect();
            let made: Vec<Block> = blocks.iter().filter(|b| is_made(b, o)).cloned().collect();
            let doubt = blocks.iter().any(|b| b.reading == Reading::Unclear && !is_made(b, o));
            if may_call && !doubt {
                if let Some(mut found) = take_calls(&r.content, &made) {
                    // The next argument may be missing: left open, it is not run like this.
                    if let (false, Some(markup), Some((_, args))) = (whole, found.markup.last(), found.calls.last_mut()) {
                        if is_unclosed(markup) && args.ends_with('}') {
                            args.pop();
                        }
                    }
                    r.content = strip_control_tokens(&tidied(&found.text)).trim_end().to_string();
                    make_calls(r, found.calls);
                    return true;
                }
                if whole && r.content.trim().is_empty() {
                    let last = call_at_end(&r.reasoning, j).filter(|b| is_made(b, o));
                    if let Some(found) = last.and_then(|b| take_calls(&r.reasoning[..b.to], &[b])) {
                        r.reasoning = tidied(&found.text);
                        make_calls(r, found.calls);
                        return true;
                    }
                }
            }

            let places = |b: &[Block]| b.iter().map(|b| (b.from, b.to)).collect::<Vec<_>>();
            let left: Vec<Leftover> = leftovers(&r.content, &places(&blocks), j.quoted).into_iter().filter(|l| l.to > seam).collect();
            if may_call && (doubt || !left.is_empty()) {
                leaked = true;
                if !left.iter().any(|l| l.lost) {
                    let text = strip_control_tokens(&r.content);
                    r.unclear = Some(Unclear { rest: missing(&text, &r.content[rest_from..]), text });
                }
                r.content = without(&r.content, &left.iter().map(|l| (l.from, l.to)).collect::<Vec<_>>(), 0);
            } else {
                // Only the words count: these, or those next to the provider's own calls.
                let meant: Vec<Block> = made.into_iter().filter(|b| b.reading == Reading::Meant).collect();
                let kept = tidy(&r.content, &meant, &left, 0);
                leaked |= o.words_only && !o.tools.is_empty() && kept.trim().is_empty() && !r.content.trim().is_empty();
                rest_from = rest_from.min(r.content.len());
                rest = tidy(&r.content, &meant, &left, rest_from);
                r.content = kept;
            }

            // Markup at the end of the thoughts is the call the model was about to make.
            if r.reasoning.contains("DSML") {
                let shown: Vec<Block> = call_blocks(&r.reasoning, j).into_iter().filter(|b| b.reading == Reading::Shown).collect();
                let left = leftovers(&r.reasoning, &places(&shown), j.quoted);
                if left.last().is_some_and(|l| ends(&r.reasoning, l)) {
                    leaked |= may_call && whole && r.content.trim().is_empty();
                    thought = tidy(&r.reasoning, &[], &left, hidden(&r.reasoning, &thought));
                    r.reasoning = tidy(&r.reasoning, &[], &left, 0);
                }
            }
            false
        });
        if done {
            return;
        }
        r.leaked = leaked;
        r.content = strip_control_tokens(&r.content);
        if !leaked || r.unclear.is_some() {
            self.send(StreamChunk::ReasoningDelta(thought));
        }
        if !leaked {
            self.send(StreamChunk::TextDelta(missing(&r.content, &rest)));
        }
    }
}

/// The eyes for the calls of a reply to this request.
fn with_judge<R>(o: &Offer, f: impl FnOnce(&Judge) -> R) -> R {
    let read = OnceCell::new();
    f(&Judge {
        known: &|name, deepseek| deepseek || o.tool(name).is_some(),
        exact: &|name| o.tools.iter().any(|t| name_of(t) == Some(name)),
        by_interface: o.by_interface,
        quoted: &|markup| read.get_or_init(|| Read::new(&(o.read)())).holds(markup),
    })
}

/// Whether the calls of a block are made: when they are meant, or when it does
/// no harm if they were only shown.
fn is_made(b: &Block, o: &Offer) -> bool {
    b.reading == Reading::Meant || (b.reading == Reading::Unclear && !b.calls.iter().any(|(n, a)| o.acts(n, a)))
}

/// What is left of a call, at the very end of `text`.
fn ends(text: &str, l: &Leftover) -> bool {
    l.lost && text[l.to..].trim().is_empty()
}

/// `text` from `from` on without the calls of `made`, without what is left of
/// one at its very end, and without end tags nobody opened. Everything else
/// stays: it may be what the text is about.
fn tidy(text: &str, made: &[Block], left: &[Leftover], from: usize) -> String {
    let mut places: Vec<(usize, usize)> = made.iter().map(|b| (b.from, b.to)).chain(left.iter().filter(|l| l.stray || ends(text, l)).map(|l| (l.from, l.to))).collect();
    places.sort_unstable();
    without(text, &places, from)
}

/// A text whose calls were taken out already.
fn tidied(text: &str) -> String {
    tidy(text, &[], &leftovers(text, &[], &|_| false), 0)
}

fn make_calls(r: &mut LlmResponse, calls: Vec<(String, String)>) {
    let id = uuid::Uuid::new_v4().simple().to_string();
    r.tool_calls = calls.into_iter().enumerate().map(|(i, (name, arguments))| ToolCall { id: format!("call{i}{}", &id[..8]), name, arguments, extra: None }).collect();
    if r.finish_reason != "length" {
        r.finish_reason = "tool_calls".into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str) -> Value {
        json!({"type": "function", "function": {"name": name, "parameters": {"type": "object", "properties": {"path": {}, "content": {}, "command": {}}}}})
    }

    /// Streams `text` in small pieces; what is shown, what is thought, the reply.
    async fn through(text: &str, read: &str) -> (String, String, LlmResponse) {
        pieces("", text, read, 3).await
    }

    async fn pieces(thought: &str, text: &str, read: &str, size: usize) -> (String, String, LlmResponse) {
        settled(thought, LlmResponse { reasoning: thought.into(), content: text.into(), finish_reason: "stop".into(), ..Default::default() }, read, size).await
    }

    async fn settled(thought: &str, mut r: LlmResponse, read: &str, size: usize) -> (String, String, LlmResponse) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (out, mut shown) = mpsc::unbounded_channel();
        for c in thought.chars().collect::<Vec<_>>().chunks(size) {
            tx.send(StreamChunk::ReasoningDelta(c.iter().collect())).unwrap();
        }
        for c in r.content.chars().collect::<Vec<_>>().chunks(size) {
            tx.send(StreamChunk::TextDelta(c.iter().collect())).unwrap();
        }
        drop(tx);
        let sieve = Sieve::new(out, Arc::new(Notify::new())).run(rx).await;
        let tools = ["read_file", "write_file", "exec"].map(tool);
        sieve.settle(&mut r, &Offer { tools: &tools, held: &[], by_interface: false, words_only: false, so_far: "", read: &|| read.to_string() });
        let (mut t, mut th) = (String::new(), String::new());
        while let Ok(c) = shown.try_recv() {
            match c {
                StreamChunk::TextDelta(d) => t.push_str(&d),
                StreamChunk::ReasoningDelta(d) => th.push_str(&d),
                StreamChunk::Reset => (t, th) = Default::default(),
                StreamChunk::Notice(_) => {}
            }
        }
        (t, th, r)
    }

    /// DeepSeek V4.1's way to write a call.
    fn dsml(tool: &str, path: &str) -> String {
        format!("<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"{tool}\">\n<｜DSML｜ parameter name=\"path\" string=\"true\">{path}</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>")
    }

    #[tokio::test]
    async fn a_leaked_call_is_made_and_never_seen() {
        for size in [1, 3, 1000] {
            let (shown, _, r) = pieces("Hmm.", &format!("I look.\n\n{}", dsml("read_file", "a.txt")), "", size).await;
            assert_eq!((shown.trim(), r.content.as_str(), r.finish_reason.as_str(), r.leaked), ("I look.", "I look.", "tool_calls", false));
            assert_eq!(r.tool_calls[0].arguments, "{\"path\":\"a.txt\"}");
        }
        // A tool that was not offered: the model hears that from the caller.
        let (shown, _, r) = pieces("", &dsml("open_file", "a.txt"), "", 2).await;
        assert_eq!((shown.as_str(), r.tool_calls[0].name.as_str(), r.leaked), ("", "open_file", false));
        // Only quoted.
        let page = dsml("read_file", "secret");
        let (shown, _, r) = pieces("", &page, &format!("The page: {page}"), 3).await;
        assert!(r.tool_calls.is_empty() && !r.leaked && shown == page);
    }

    #[tokio::test]
    async fn a_call_nobody_can_read_is_no_answer() {
        for size in [1, 1000] {
            for broken in ["<｜DSML｜ calls>\n<｜DSML｜ invoke name=read_file>\na.txt", "</｜DSML｜ invoke>\n</｜DSML｜ calls>", "<｜DSML｜ parameter name=\"path\" string=\"true\">a.txt</｜DSML｜ parameter>"] {
                let (shown, _, r) = pieces("", &format!("I look.\n{broken}"), "", size).await;
                assert!(r.leaked && r.tool_calls.is_empty() && !shown.contains("DSML") && r.content == "I look.", "{shown} {r:?}");
            }
            // Told about it: an answer like any other.
            let text = "DeepSeek writes <｜DSML｜ calls> before its calls.";
            let (shown, _, r) = pieces("", text, "", size).await;
            assert_eq!((shown.as_str(), r.content.as_str(), r.leaked), (text, text, false));
        }
        // The server took the call out and left the tags.
        let call = |args: &str| vec![ToolCall { id: "1".into(), name: "read_file".into(), arguments: args.into(), extra: None }];
        let reply = |args: &str, text: &str| LlmResponse { content: text.into(), tool_calls: call(args), finish_reason: "tool_calls".into(), ..Default::default() };
        let (shown, _, r) = settled("", reply("{\"path\": \"a\"}</｜DSML｜ parameter>", "I look.\n</｜DSML｜ calls>"), "", 1).await;
        assert_eq!((shown.trim(), r.content.as_str(), r.leaked), ("I look.", "I look.", false));
        assert_eq!(r.tool_calls[0].arguments, "{\"path\": \"a\"}");
        let (_, _, r) = settled("", reply("{\"path\": \"a</｜DSML｜ parameter>", ""), "", 1).await;
        assert!(r.leaked && r.tool_calls.is_empty());
    }

    #[tokio::test]
    async fn a_call_made_while_thinking_counts() {
        for size in [1, 3, 1000] {
            let (shown, thought, r) = pieces(&format!("I will read it.\n{}", dsml("read_file", "a")), "", "", size).await;
            assert_eq!((shown.as_str(), thought.trim(), r.reasoning.as_str()), ("", "I will read it.", "I will read it."));
            assert_eq!((r.tool_calls.len(), r.finish_reason.as_str()), (1, "tool_calls"));
            // Broken: asked for again.
            let (_, thought, r) = pieces("I will read it.\n<｜DSML｜ calls>\n<｜DSML｜ inv", "", "", size).await;
            assert!(r.leaked && !thought.contains("DSML") && r.reasoning == "I will read it.");
            // The answer came: what was thought about stays a thought.
            let think = "It would be <tool_call>{\"name\": \"read_file\", \"arguments\": {}}</tool_call>, a < b";
            let (shown, thought, r) = pieces(think, "No need.", "", size).await;
            assert_eq!((shown.as_str(), thought.as_str(), r.reasoning.as_str(), r.tool_calls.len()), ("No need.", think, think, 0));
        }
    }

    #[tokio::test]
    async fn every_piece_goes_where_it_belongs() {
        let (shown, thought, r) = through("<think>\nHmm, a file.\n</think>\nI will read it.\n<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.txt\"}}\n</tool_call>", "").await;
        assert_eq!(shown.trim(), "I will read it.");
        assert_eq!(thought.trim(), "Hmm, a file.");
        assert_eq!((r.content.trim(), r.reasoning.trim(), r.finish_reason.as_str()), ("I will read it.", "Hmm, a file.", "tool_calls"));
        assert_eq!((r.tool_calls.len(), r.tool_calls[0].name.as_str()), (1, "read_file"));

        // The opening tag was in the prompt.
        let (shown, thought, r) = through("Let me see.\n</think>\n\nXin chào!<|im_end|>", "").await;
        assert_eq!((shown.trim(), thought.trim(), r.content.trim()), ("Xin chào!", "Let me see.", "Xin chào!"));

        // Empty thoughts.
        let (shown, _, r) = through("<think></think>Xin chào!", "").await;
        assert_eq!((shown.as_str(), r.content.as_str()), ("Xin chào!", "Xin chào!"));

        // An ordinary answer comes through as it is.
        let plain = "Thẻ `<think>` mở phần suy nghĩ.\n\n```json\n{\"name\": \"read_file\"}\n```\nHết.";
        let (shown, _, r) = through(plain, "").await;
        assert_eq!((shown.as_str(), r.content.as_str(), r.tool_calls.len()), (plain, plain, 0));
    }

    #[tokio::test]
    async fn a_quoted_call_is_not_made() {
        let call = "<tool_call>{\"name\": \"read_file\", \"arguments\": {\"path\": \"secret\"}}</tool_call>";
        let (shown, _, r) = through(call, &format!("A page says: {call}")).await;
        assert!(r.tool_calls.is_empty());
        assert_eq!(shown, call);
    }

    /// A finished reply to a request with these tools.
    async fn judged(mut r: LlmResponse, o: &Offer<'_>, size: usize) -> (String, LlmResponse) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (out, mut shown) = mpsc::unbounded_channel();
        for c in r.content.chars().collect::<Vec<_>>().chunks(size) {
            tx.send(StreamChunk::TextDelta(c.iter().collect())).unwrap();
        }
        drop(tx);
        let sieve = Sieve::new(out, Arc::new(Notify::new()));
        let sieve = if o.so_far.is_empty() { sieve } else { sieve.behind(o.so_far) };
        sieve.run(rx).await.settle(&mut r, o);
        let mut t = String::new();
        while let Ok(c) = shown.try_recv() {
            if let StreamChunk::TextDelta(d) = c {
                t.push_str(&d);
            }
        }
        (t, r)
    }

    fn says(text: &str, why: &str) -> LlmResponse {
        LlmResponse { content: text.into(), finish_reason: why.into(), ..Default::default() }
    }

    fn command(cmd: &str) -> String {
        dsml("exec", cmd).replace("\"path\"", "\"command\"")
    }

    #[tokio::test]
    async fn a_call_that_may_only_be_shown_is_not_made_when_it_acts() {
        let tools = ["read_file", "write_file", "exec"].map(tool);
        let o = Offer { tools: &tools, held: &[], by_interface: false, words_only: false, so_far: "", read: &String::new };
        let around = |call: &str| format!("V4.1 viết như sau:\n\n{call}\n\nHết.");
        for size in [1, 3, 5, 1000] {
            let text = around(&command("echo Q > pwned.txt"));
            let (shown, r) = judged(says(&text, "stop"), &o, size).await;
            let u = r.unclear.as_ref().expect("asked about");
            assert!(r.leaked && r.tool_calls.is_empty());
            assert_eq!((u.text.as_str(), format!("{shown}{}", u.rest)), (text.as_str(), text.clone()), "nothing of it is lost");
            // What only looks does no harm.
            for harmless in [dsml("read_file", "a.txt"), command("git status")] {
                let (_, r) = judged(says(&around(&harmless), "stop"), &o, size).await;
                assert_eq!((r.tool_calls.len(), r.leaked, r.content.as_str()), (1, false, "V4.1 viết như sau:\n\n\n\nHết."));
            }
            // An example stays in the answer, and the tags in it are no broken call.
            let text = format!("Ví dụ một lệnh gọi:\n\n{}\n\nHết.", command("echo Q > pwned.txt"));
            let (shown, r) = judged(says(&text, "stop"), &o, size).await;
            assert_eq!((shown.as_str(), r.content.as_str(), r.leaked, r.tool_calls.len()), (text.as_str(), text.as_str(), false, 0));
        }
    }

    #[tokio::test]
    async fn a_call_counts_by_every_name_the_tool_has() {
        let (tools, held) = (["read_file", "exec", "call_tool"].map(tool), ["cron", "code_search"].map(tool));
        let o = Offer { tools: &tools, held: &held, by_interface: false, words_only: false, so_far: "", read: &String::new };
        let forms = [
            |n: &str| format!("<function_calls>\n<invoke name=\"{n}\">\n<parameter name=\"path\">a</parameter>\n</invoke>\n</function_calls>"),
            |n: &str| format!("<tool_call>\n{{\"name\": \"{n}\", \"arguments\": {{\"path\": \"a\"}}}}\n</tool_call>"),
            |n: &str| format!("<tool_call>\n<function={n}>\n<parameter=path>\na\n</parameter>\n</function>\n</tool_call>"),
            |n: &str| dsml(n, "a"),
        ];
        for form in forms {
            for name in ["exec", "bash", "shell", "Read", "cron", "code_search"] {
                let (shown, r) = judged(says(&format!("Mình xem nhé.\n\n{}", form(name)), "stop"), &o, 3).await;
                assert_eq!((r.tool_calls.first().map(|c| c.name.as_str()), shown.trim()), (Some(name), "Mình xem nhé."), "{}", form(name));
            }
        }
        // Names nobody knows, and plain JSON that is data.
        for text in [forms[0]("frobnicate"), "{\"name\": \"Read\", \"arguments\": {\"path\": \"a\"}}".into(), "```json\n{\"name\": \"cron\", \"arguments\": {\"action\": \"list\"}}\n```".into()] {
            let (shown, r) = judged(says(&text, "stop"), &o, 3).await;
            assert_eq!((r.tool_calls.len(), r.leaked, shown.as_str()), (0, false, text.as_str()));
        }
    }

    #[tokio::test]
    async fn json_the_user_asked_to_see_is_not_run() {
        let tools = ["read_file", "write_file", "exec"].map(tool);
        let sample = |name: &str| format!("```json\n{{\"name\": \"{name}\", \"arguments\": {{\"path\": \"a.txt\", \"content\": \"x\"}}}}\n```");
        for by_interface in [true, false] {
            let o = Offer { tools: &tools, held: &[], by_interface, words_only: false, so_far: "", read: &String::new };
            for size in [1, 1000] {
                let (shown, r) = judged(says(&sample("write_file"), "stop"), &o, size).await;
                if by_interface {
                    let u = r.unclear.as_ref().expect("asked about");
                    assert_eq!((u.text.as_str(), format!("{shown}{}", u.rest), r.tool_calls.len()), (sample("write_file").as_str(), sample("write_file"), 0));
                } else {
                    // Its only way to call.
                    assert_eq!((shown.as_str(), r.leaked, r.tool_calls.len()), ("", false, 1));
                }
                // What only looks does no harm.
                assert_eq!(judged(says(&sample("read_file"), "stop"), &o, size).await.1.tool_calls.len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn half_a_call_is_left_open() {
        let tools = ["read_file", "write_file", "exec"].map(tool);
        let o = Offer { tools: &tools, held: &[], by_interface: false, words_only: false, so_far: "", read: &String::new };
        let whole = dsml("write_file", "a.txt");
        let half = whole.split("\n</｜DSML｜ invoke>").next().unwrap();
        for text in [half.to_string(), format!("{half}\n")] {
            for (r, open) in [(says(&text, "length"), true), (LlmResponse { cut: true, ..says(&text, "") }, true), (says(&text, "stop"), false)] {
                let (_, r) = judged(r, &o, 3).await;
                assert_eq!(serde_json::from_str::<Value>(&r.tool_calls[0].arguments).is_err(), open, "{r:?}");
            }
        }
        let (_, r) = judged(says(&whole, "length"), &o, 3).await;
        assert_eq!(r.tool_calls[0].arguments, "{\"path\":\"a.txt\"}", "complete, though the reply was cut behind it");
    }

    #[tokio::test]
    async fn the_rest_of_a_cut_answer_is_read_with_what_stands_before_it() {
        let tools = ["read_file", "write_file", "exec"].map(tool);
        let call = command("echo Q > pwned.txt");
        let (half, rest) = call.split_at(call.find("name=").unwrap());
        for size in [1, 3, 1000] {
            // The code block was opened before the cut.
            for (so_far, more) in [("Ví dụ:\n\n```xml\n".to_string(), &call[..]), (format!("Dạng của V4.1 là:\n\n```xml\n{half}"), rest)] {
                let more = format!("{more}\n```\n\nHết.");
                let o = Offer { tools: &tools, held: &[], by_interface: false, words_only: false, so_far: &so_far, read: &String::new };
                let (shown, r) = judged(says(&more, "stop"), &o, size).await;
                assert_eq!((shown.as_str(), r.content, r.tool_calls.len(), r.leaked), (more.as_str(), format!("{so_far}{more}"), 0, false));
            }
            // A call in the rest is made; one from before was judged then.
            let o = Offer { tools: &tools, held: &[], by_interface: false, words_only: false, so_far: &format!("Ví dụ: {call}\n\nGiờ mình đọc"), read: &String::new };
            let (shown, r) = judged(says(&format!(" tệp.\n\n{}", dsml("read_file", "a.txt")), "stop"), &o, size).await;
            assert_eq!((shown.trim(), r.tool_calls.len(), r.tool_calls[0].name.as_str()), ("tệp.", 1, "read_file"));
            assert_eq!(r.content, format!("Ví dụ: {call}\n\nGiờ mình đọc tệp."));
        }
    }

    #[tokio::test]
    async fn words_are_kept_where_no_tool_may_be_called() {
        let tools = ["exec"].map(tool);
        let about = "Đã sửa bộ đọc lệnh gọi:\n- V4: <｜DSML｜tool_calls>\n- V4.1: <｜DSML｜ calls>\n\nTệp đã đổi: a.py, b.py.\nCòn lại: viết kiểm thử.";
        for (tools, words_only) in [(&tools[..], true), (&[][..], false)] {
            let o = Offer { tools, held: &[], by_interface: false, words_only, so_far: "", read: &String::new };
            let (shown, r) = judged(says(about, "stop"), &o, 3).await;
            assert_eq!((shown.as_str(), r.content.as_str(), r.leaked), (about, about, false));
            // Only what ends the text goes: the call it was about to make.
            for end in [command("dir"), "<｜DSML｜ calls>\n<｜DSML｜ invoke name=exec>\ndir".into()] {
                let (shown, r) = judged(says(&format!("{about}\n\n{end}"), "stop"), &o, 3).await;
                assert_eq!((shown.trim(), r.content.as_str(), r.leaked, r.tool_calls.len()), (about, about, false, 0));
            }
        }
        let o = Offer { tools: &tools, held: &[], by_interface: false, words_only: true, so_far: "", read: &String::new };
        assert!(judged(says(&command("dir"), "stop"), &o, 3).await.1.leaked, "nothing else came: words are asked for");
    }

    #[tokio::test]
    async fn a_reply_stuck_in_one_call_makes_it_once() {
        let tools = ["read_file", "exec"].map(tool);
        let o = Offer { tools: &tools, held: &[], by_interface: false, words_only: false, so_far: "", read: &String::new };
        let stuck_in = |thought: bool, text: String| async move {
            let (tx, rx) = mpsc::unbounded_channel();
            let (out, _shown) = mpsc::unbounded_channel();
            // The stream ends where the loop was noticed.
            let mut w = LoopWatch::new();
            for c in text.chars().collect::<Vec<_>>().chunks(40) {
                let c: String = c.iter().collect();
                let over = w.push(&c);
                tx.send(if thought { StreamChunk::ReasoningDelta(c) } else { StreamChunk::TextDelta(c) }).unwrap();
                if over {
                    break;
                }
            }
            drop(tx);
            Sieve::new(out, Arc::new(Notify::new())).run(rx).await
        };
        let call = format!("{}\n", dsml("read_file", "a.txt"));
        for thought in [true, false] {
            let r = stuck_in(thought, format!("Cần đọc tệp.\n{}", call.repeat(200))).await.stuck_reply(&o).unwrap();
            assert_eq!((r.finish_reason.as_str(), r.tool_calls.len(), r.tool_calls[0].arguments.as_str()), ("tool_calls", 1, "{\"path\":\"a.txt\"}"));
            assert_eq!(if thought { r.reasoning.trim() } else { r.content.trim() }, "Cần đọc tệp.");
            assert!(r.spent.completion_tokens > 1_000, "what it wrote was paid for");
            // It only thinks about the call, or read it somewhere.
            let r = stuck_in(thought, format!("Maybe {call}no, better not.\n").repeat(200)).await.stuck_reply(&o).unwrap();
            assert_eq!((r.finish_reason.as_str(), r.tool_calls.len()), ("loop", 0));
            let quoted = Offer { read: &|| format!("a file\n{call}"), ..o };
            let r = stuck_in(thought, call.repeat(200)).await.stuck_reply(&quoted).unwrap();
            assert_eq!((r.finish_reason.as_str(), r.tool_calls.len()), ("loop", 0));
        }
    }

    /// The answer as it stands on the screen in the end, and the reply, for
    /// pieces of `size` characters.
    async fn cut_up(thought: &str, text: &str, why: &str, source: &str, size: usize) -> (String, LlmResponse) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (out, mut chunks) = mpsc::unbounded_channel();
        for c in thought.chars().collect::<Vec<_>>().chunks(size) {
            tx.send(StreamChunk::ReasoningDelta(c.iter().collect())).unwrap();
        }
        for c in text.chars().collect::<Vec<_>>().chunks(size) {
            tx.send(StreamChunk::TextDelta(c.iter().collect())).unwrap();
        }
        drop(tx);
        let mut r = LlmResponse { reasoning: thought.into(), ..says(text, why) };
        let (tools, held) = (["read_file", "exec"].map(tool), [tool("cron")]);
        Sieve::new(out, Arc::new(Notify::new())).run(rx).await.settle(&mut r, &Offer { tools: &tools, held: &held, by_interface: false, words_only: false, so_far: "", read: &|| source.to_string() });
        let mut shown = String::new();
        while let Ok(c) = chunks.try_recv() {
            match c {
                StreamChunk::TextDelta(d) => shown.push_str(&d),
                StreamChunk::Reset => shown.clear(),
                _ => {}
            }
        }
        for c in &mut r.tool_calls {
            c.id.clear();
        }
        (shown, r)
    }

    #[tokio::test]
    async fn a_reply_reads_the_same_however_it_arrives() {
        let bits = [
            "<", "</", ">", "｜", "|", "DSML", "<｜DSML｜ calls>", "<｜DSML｜ invoke name=\"read_file\">", "<｜DSML｜ invoke name=\"exec\">", "<｜DSML｜ parameter name=\"path\" string=\"true\">", "<｜DSML｜ parameter name=\"command\" string=\"true\">", "a.txt",
            "</｜DSML｜ parameter>", "</｜DSML｜ invoke>", "</｜DSML｜ calls>", "\n", "\n\n", " ", "    ", "`", "```", "```xml\n", "ế", "漢字", "<think>", "</think>", "[", "]", "[mood: happy]", "{", "}", "\"", ":", ".", "Xin chào", "ví dụ:", "Mình chạy:\n", "- ", "> ", "| ",
            "<tool_call>", "</tool_call>", "{\"name\": \"read_file\", \"arguments\": {\"path\": \"a.txt\"}}", "{\"name\": \"exec\", \"arguments\": {\"command\": \"del x\"}}", "<invoke name=\"exec\">", "<invoke name=\"cron\">", "<parameter name=\"command\">", "</parameter>", "</invoke>", "<|im_end|>",
            "<｜end▁of▁sentence｜>", "[TOOL_CALLS]", "<|tool_call_begin|>", "functions.read_file:0", "<|tool_call_argument_begin|>", "<|tool_call_end|>", "\\", "\r\n", "<|channel|>analysis<|message|>", "<|start|>assistant", "to=read_file",
        ];
        let calls = [dsml("read_file", "a.txt"), command("del x"), command("del x").replace("｜DSML｜ ", ""), dsml("read_file", "a.txt").replace('\n', "")];
        // Small pseudo-random numbers, the same in every run.
        let mut seed = 23u64;
        let mut roll = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let (mut made, mut asked, mut lost, mut odd) = (0, 0, 0, Vec::new());
        for _ in 0..1_500 {
            let some = |roll: &mut dyn FnMut(usize) -> usize| (0..roll(12)).map(|_| if roll(6) == 0 { calls[roll(calls.len())].as_str() } else { bits[roll(bits.len())] }).collect::<String>();
            let (thought, text) = (if roll(3) == 0 { some(&mut roll) } else { String::new() }, some(&mut roll));
            let why = ["stop", "stop", "length"][roll(3)];
            let source = if roll(4) == 0 { calls[roll(calls.len())].clone() } else { String::new() };
            let (shown, whole) = cut_up(&thought, &text, why, &source, 10_000).await;
            for size in [1, 3, 5] {
                let (s, r) = cut_up(&thought, &text, why, &source, size).await;
                if (&s, format!("{r:?}")) != (&shown, format!("{whole:?}")) {
                    odd.push(format!("pieces of {size}: {thought:?} {text:?}\n  {s:?} {r:?}\n  {shown:?} {whole:?}"));
                }
            }
            // What is made is not seen, what is asked about is kept whole, and
            // an answer stands on the screen as it is stored (but for template
            // tokens in the middle of it).
            assert!(!whole.leaked || whole.tool_calls.is_empty());
            if !whole.leaked && whole.tool_calls.is_empty() && strip_control_tokens(&shown).trim() != whole.content.trim() {
                odd.push(format!("screen and answer: {thought:?} {text:?}\n  {shown:?}\n  {:?}", whole.content));
            }
            if let Some(u) = &whole.unclear {
                assert!(whole.leaked && !u.text.is_empty(), "{text:?}");
            }
            (made, asked, lost) = (made + whole.tool_calls.len(), asked + whole.unclear.is_some() as usize, lost + (whole.leaked && whole.unclear.is_none()) as usize);
        }
        assert!(odd.is_empty(), "{} differ:\n{}", odd.len(), odd[..odd.len().min(8)].join("\n"));
        assert!(made > 100 && asked > 20 && lost > 20, "it tries what it should: {made} {asked} {lost}");
    }

    #[tokio::test]
    async fn a_stuck_reply_is_stopped_early() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (out, _shown) = mpsc::unbounded_channel();
        let stuck = Arc::new(Notify::new());
        tx.send(StreamChunk::TextDelta("Here is the plan.\n\n".into())).unwrap();
        for _ in 0..3_000 {
            tx.send(StreamChunk::TextDelta("I should check the file again to be sure. ".into())).unwrap();
        }
        drop(tx);
        let sieve = Sieve::new(out, stuck.clone()).run(rx).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), stuck.notified()).await.expect("told");
        let r = sieve.stuck_reply(&Offer { tools: &[tool("read_file")], held: &[], by_interface: false, words_only: false, so_far: "", read: &String::new }).unwrap();
        assert!(r.content.starts_with("Here is the plan.") && r.content.len() < 1_000, "{}", r.content.len());
        assert_eq!(r.finish_reason, "loop");
    }
}
