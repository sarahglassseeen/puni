//! A model's reply on its way from the stream to the screen: reasoning, tool
//! calls and template tokens written into the answer text are put where they
//! belong, and a reply that only repeats itself is noticed. The rules are in
//! [`crate::stream_text`].

use std::sync::Arc;
use tokio::sync::{mpsc, Notify};

use crate::providers::{LlmResponse, StreamChunk, ToolCall};
use crate::stream_text::{strip_control_tokens, tool_calls_in_text, CallHold, LoopWatch, Part, ThinkFilter};
use serde_json::Value;

pub struct Sieve {
    out: mpsc::UnboundedSender<StreamChunk>,
    /// Told once the reply repeats itself.
    stuck: Arc<Notify>,
    think: ThinkFilter,
    hold: CallHold,
    /// The answer and the reasoning so far, as they are meant.
    text: String,
    reasoning: String,
    /// Reasoning that was taken out of the answer text.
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
            text: String::new(),
            reasoning: String::new(),
            moved: false,
            text_watch: LoopWatch::new(),
            reasoning_watch: LoopWatch::new(),
            looping: false,
            streamed: false,
        }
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
        self.send(StreamChunk::ReasoningDelta(t));
    }

    fn parts(&mut self, parts: Vec<Part>) {
        for p in parts {
            match p {
                Part::Text(t) => {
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
                    self.send(StreamChunk::ReasoningDelta(self.reasoning.clone()));
                    let shown = self.hold.push(&self.text.clone());
                    self.send(StreamChunk::TextDelta(shown));
                }
            }
        }
    }

    /// Everything the stream brings, until it ends.
    pub async fn run(mut self, mut rx: mpsc::UnboundedReceiver<StreamChunk>) -> Sieve {
        while let Some(c) = rx.recv().await {
            match c {
                StreamChunk::TextDelta(t) => {
                    let parts = self.think.push(&t);
                    self.parts(parts);
                }
                StreamChunk::ReasoningDelta(t) => self.reasoning(t),
                StreamChunk::Reset => {
                    let _ = self.out.send(StreamChunk::Reset);
                    self = Sieve { streamed: self.streamed, ..Sieve::new(self.out, self.stuck) };
                }
                notice => self.send(notice),
            }
            if self.looping {
                self.stuck.notify_one();
            }
        }
        let parts = self.think.finish();
        self.parts(parts);
        self
    }

    /// The reply got stuck: what it said before that.
    pub fn stuck_reply(mut self) -> Option<LlmResponse> {
        if !self.looping {
            return None;
        }
        // What was held back is part of the loop or of nothing.
        let keep = self.text_watch.good().min(self.text.len());
        let keep = (0..=keep).rev().find(|i| self.text.is_char_boundary(*i)).unwrap_or(0);
        self.text.truncate(keep);
        Some(LlmResponse { content: strip_control_tokens(&self.text), reasoning: self.reasoning, finish_reason: "loop".into(), ..Default::default() })
    }

    /// Puts a finished reply right. `tools`: what was offered; `read`: what the
    /// model had just read, in case it only quotes a call from there.
    pub fn settle(mut self, r: &mut LlmResponse, tools: &[Value], read: &str) {
        if self.moved {
            r.reasoning = std::mem::take(&mut self.reasoning);
            r.content = std::mem::take(&mut self.text);
        }
        let known = |name: &str| tools.iter().any(|t| t.pointer("/function/name").and_then(Value::as_str) == Some(name));
        if r.tool_calls.is_empty() && !tools.is_empty() {
            if let Some(found) = tool_calls_in_text(&r.content, &known).filter(|f| !f.is_quoted_from(read)) {
                let id = uuid::Uuid::new_v4().simple().to_string();
                r.content = strip_control_tokens(&found.text).trim_end().to_string();
                r.tool_calls = found.calls.into_iter().enumerate().map(|(i, (name, arguments))| ToolCall { id: format!("call{i}{}", &id[..8]), name, arguments, extra: None }).collect();
                if r.finish_reason != "length" {
                    r.finish_reason = "tool_calls".into();
                }
                return;
            }
        }
        let rest = self.hold.finish();
        self.send(StreamChunk::TextDelta(rest));
        r.content = strip_control_tokens(&r.content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Streams `text` in small pieces; what is shown, what is thought, the reply.
    async fn through(text: &str, read: &str) -> (String, String, LlmResponse) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (out, mut shown) = mpsc::unbounded_channel();
        for c in text.chars().collect::<Vec<_>>().chunks(3) {
            tx.send(StreamChunk::TextDelta(c.iter().collect())).unwrap();
        }
        drop(tx);
        let sieve = Sieve::new(out, Arc::new(Notify::new())).run(rx).await;
        let mut r = LlmResponse { content: text.into(), finish_reason: "stop".into(), ..Default::default() };
        sieve.settle(&mut r, &[json!({"type": "function", "function": {"name": "read_file"}})], read);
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
        let r = sieve.stuck_reply().unwrap();
        assert!(r.content.starts_with("Here is the plan.") && r.content.len() < 1_000, "{}", r.content.len());
        assert_eq!(r.finish_reason, "loop");
    }
}
