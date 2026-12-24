//! Answers while they are written: a filter lets through what no rule can turn
//! down any more, put right already. What it shows is what [`super::mend`]
//! makes of the whole answer.

use super::super::checks::{At, Check};
use super::super::text::{self, comparable, occurrences, one_word, Edges, Part, Reader, Tidy, Wanted};
use super::super::Rule;
use super::language::Judge;
use super::percent::Offers;
use super::{held, opening, without_secrets, Asked, Spot, CONCISE};

/// How an answer is shown while the model writes it.
pub enum Show {
    /// As it comes.
    Free,
    /// Through a filter that lets nothing forbidden pass.
    Through(Box<Filter>),
    /// Only when it is complete and right.
    Whole,
}

/// How an answer to `asked` is shown under `rules`. `outside`: in a chat
/// channel, where nothing sent can be taken back.
pub fn show<'a>(rules: &[Rule], asked: impl Into<Asked<'a>>, outside: bool) -> Show {
    let asked = asked.into();
    let list = held(rules, &asked, None, Spot::Answer);
    if list.is_empty() {
        return Show::Free;
    }
    if outside {
        return Show::Whole;
    }
    let mut p = Plan::default();
    for h in &list {
        // Whether it holds may depend on words that are still to come.
        if !h.decided {
            match &h.item.check {
                // Added at the end.
                Check::Need { at: At::End | At::Any, .. } => continue,
                _ => return Show::Whole,
            }
        }
        match &h.item.check {
            Check::Phrase(x) if x.trim() == "—" => p.want.no_dash = true,
            Check::Phrase(x) if one_word(x) => p.words.push(comparable(x)),
            Check::Phrase(x) => p.phrases.push(comparable(x)),
            Check::Percent { n, topics } => {
                let mut o = Offers::new(*n, topics);
                o.asked(asked.now);
                if o.wanted.is_some() {
                    // Whether "Dạ được" agrees to it is told by the rest.
                    return Show::Whole;
                }
                p.offers.push(o);
            }
            Check::NoEmoji => p.want.no_emoji = true,
            Check::NoMarkdown => p.want.plain = true,
            Check::Secret => p.secret = true,
            Check::Answer(l) => p.lang.extend(Some(Judge::new(&asked, *l)).filter(|j| !j.lifted)),
            Check::NotIn(l) => p.lang.extend(Some(Judge::never(&asked, *l)).filter(|j| !j.lifted)),
            Check::Format("direct") => p.direct = true,
            Check::Format("concise") => p.concise = true,
            Check::Need { text, at: At::Start } => p.starts.push(text.clone()),
            Check::NotAt { text, at: At::Start } => p.never.push(text.clone()),
            Check::Need { .. } => {}
            _ => return Show::Whole,
        }
    }
    // Marks and accents make a phrase longer than its letters.
    p.keep = p.phrases.iter().chain(&p.words).map(|x| x.len() * 2 + 12).max().unwrap_or(0);
    if p.nothing() { Show::Free } else { Show::Through(Box::new(Filter::new(p))) }
}

/// What a filter looks for.
#[derive(Default)]
struct Plan {
    phrases: Vec<Vec<char>>,
    /// Phrases of one word that programs use too.
    words: Vec<Vec<char>>,
    offers: Vec<Offers>,
    want: Wanted,
    direct: bool,
    concise: bool,
    starts: Vec<String>,
    /// What it must not open with.
    never: Vec<String>,
    lang: Vec<Judge>,
    /// Keys and passwords are hidden.
    secret: bool,
    /// Characters held back.
    keep: usize,
}

impl Plan {
    fn nothing(&self) -> bool {
        self.keep == 0 && self.offers.is_empty() && self.want.nothing() && self.lang.is_empty() && self.starts.is_empty() && self.never.is_empty() && !self.direct && !self.concise && !self.secret
    }
}

/// How much of an answer tells its language.
const BEGINNING: usize = 160;

/// Lets an answer through as it comes, as far as nothing in it can break a
/// rule; what code puts right is right already when it is shown.
pub struct Filter {
    plan: Plan,
    /// The opening and the language are decided on.
    opened: bool,
    /// Come, not looked at: the line that is being written.
    raw: String,
    tidy: Tidy,
    /// What of that line was handed on.
    begun: String,
    /// Line breaks that wait for the next words.
    breaks: usize,
    /// It opens as a rule wants it.
    started: bool,
    /// Put right, not shown.
    waiting: String,
    /// The end of what was shown, and its last line.
    shown: String,
    line: String,
    /// The last lines as the model wrote them: they may name a password.
    above: String,
    /// Inside a private key, which has several lines.
    in_key: bool,
    /// Read what was shown, line by line.
    reader: Reader,
    offers: Vec<Offers>,
    /// Characters shown outside code.
    count: usize,
    broken: bool,
}

impl Filter {
    fn new(plan: Plan) -> Self {
        Self {
            opened: plan.lang.is_empty() && !plan.direct,
            started: plan.starts.is_empty() && plan.never.is_empty(),
            tidy: Tidy::new(plan.want),
            offers: plan.offers.clone(),
            plan,
            raw: String::new(),
            begun: String::new(),
            breaks: 0,
            waiting: String::new(),
            shown: String::new(),
            line: String::new(),
            above: String::new(),
            in_key: false,
            reader: Reader::default(),
            count: 0,
            broken: false,
        }
    }

    /// What may be shown now that `piece` has come.
    pub fn push(&mut self, piece: &str) -> String {
        if self.broken {
            return String::new();
        }
        self.raw.push_str(piece);
        self.release(false)
    }

    /// The rest, when the answer is complete.
    pub fn finish(&mut self) -> String {
        if self.broken {
            return String::new();
        }
        self.release(true)
    }

    /// The answer breaks a rule: nothing more of it is shown.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// The model begins its answer again.
    pub fn restart(&mut self) {
        *self = Self::new(std::mem::take(&mut self.plan));
    }

    fn release(&mut self, last: bool) -> String {
        if !self.opened && !self.open(last) {
            return String::new();
        }
        self.put_right(last);
        if !self.started {
            // Enough to see how it opens.
            let t = self.waiting.trim_start();
            let most = self.plan.starts.iter().chain(&self.plan.never).map(|s| s.chars().count()).max().unwrap_or(0);
            // (What stands behind words that go has to be there.)
            let line = self.plan.never.is_empty() && t.contains('\n');
            if t.is_empty() || !last && !line && t.chars().count() < most * 2 + 100 {
                return String::new();
            }
            for _ in 0..4 {
                let Some(x) = self.plan.never.iter().find(|x| opening::starts(&self.waiting, x)) else { break };
                match opening::without_start(&self.waiting, x, false) {
                    Some(t) => self.waiting = t,
                    None => {
                        self.broken = true;
                        return String::new();
                    }
                }
            }
            for s in &self.plan.starts {
                if !opening::starts(&self.waiting, s) {
                    self.waiting = opening::begin_with(&self.waiting, s);
                }
            }
            self.started = true;
        }
        let end = self.free(last);
        if self.broken || end == 0 {
            return String::new();
        }
        let out: String = self.waiting.drain(..end).collect();
        self.follow(&out);
        if self.broken { String::new() } else { out }
    }

    /// Decides on the opening and the language; `false` while that has to wait.
    fn open(&mut self, last: bool) -> bool {
        if self.plan.direct {
            match if last { Some(opening::without_opening(&self.raw)) } else { opening::opened(&self.raw) } {
                Some(t) => self.raw = t,
                None => return false,
            }
        }
        if !self.plan.lang.is_empty() {
            if !last && self.raw.chars().count() < BEGINNING {
                return false;
            }
            if self.plan.lang.iter().any(|j| j.wrong(&self.raw).is_some()) {
                self.broken = true;
                return false;
            }
        }
        self.opened = true;
        true
    }

    /// Takes the whole lines that have come, and of the one being written what
    /// stays as it is.
    fn put_right(&mut self, last: bool) {
        while let Some(i) = self.raw.find('\n') {
            let line: String = self.raw.drain(..=i).collect();
            self.whole(line.trim_end_matches('\n'));
        }
        if !last {
            let now = if self.plan.secret { self.tidy.begun(&self.safe()) } else { self.tidy.begun(&self.raw) };
            if let Some(more) = now.strip_prefix(self.begun.as_str()).filter(|m| !m.is_empty()).map(str::to_string) {
                self.hand_on(&more);
                self.begun = now;
            }
            return;
        }
        let line = std::mem::take(&mut self.raw);
        self.whole(&line);
        let mut rest = Vec::new();
        self.tidy.finish(&mut rest);
        self.lines(rest);
        if !self.plan.want.plain {
            self.waiting.push_str(&"\n".repeat(self.breaks.saturating_sub(1)));
        }
    }

    /// What of the line being written can hold no part of a key or a password
    /// any more: its whole words.
    fn safe(&self) -> String {
        if self.in_key || self.raw.contains("-----BEGIN") {
            return String::new();
        }
        without_secrets(&self.above, &self.raw[..self.raw.rfind(char::is_whitespace).unwrap_or(0)])
    }

    /// A line without what is hidden in it; `None` for one inside a key.
    fn hide(&mut self, line: &str) -> Option<String> {
        if self.in_key {
            self.in_key = !line.contains("-----END");
            return None;
        }
        let key = line.find("-----BEGIN").filter(|i| line[*i..].contains("PRIVATE KEY") && !line[*i..].contains("-----END"));
        self.in_key = key.is_some();
        let shown = without_secrets(&self.above, &line[..key.unwrap_or(line.len())]);
        self.above = if line.trim().is_empty() { format!("{}\n", self.above) } else { format!("{line}\n") };
        Some(if key.is_some() { shown + &say!("[hidden]", "[đã ẩn]") } else { shown })
    }

    fn whole(&mut self, line: &str) {
        let hidden;
        let line = if self.plan.secret {
            let Some(l) = self.hide(line) else { return };
            hidden = l;
            &hidden
        } else {
            line
        };
        let mut out = Vec::new();
        self.tidy.line(line, &mut out);
        self.lines(out);
    }

    fn lines(&mut self, lines: Vec<String>) {
        for l in lines {
            let begun = std::mem::take(&mut self.begun);
            self.hand_on(l.strip_prefix(begun.as_str()).unwrap_or(&l));
            self.breaks += 1;
        }
    }

    fn hand_on(&mut self, text: &str) {
        if !text.is_empty() {
            self.waiting.push_str(&"\n".repeat(std::mem::take(&mut self.breaks)));
            self.waiting.push_str(text);
        }
    }

    /// How much of what waits may be shown.
    fn free(&mut self, last: bool) -> usize {
        if !self.plan.phrases.is_empty() {
            let seen = comparable(&format!("{}{}", self.shown, self.waiting));
            self.broken |= self.plan.phrases.iter().any(|p| occurrences(&seen, p, Edges::Words) > 0);
        }
        self.broken |= !self.plan.words.is_empty() && self.says_a_word(last);
        let total = self.waiting.len();
        let mut end = total;
        if last || self.broken {
            return end;
        }
        if self.plan.keep > 0 {
            let free = self.waiting.chars().count().saturating_sub(self.plan.keep);
            let upto = self.waiting.char_indices().nth(free).map_or(total, |(i, _)| i);
            // Up to a word's end.
            end = self.waiting[..upto].char_indices().rev().find(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
        }
        if !self.offers.is_empty() {
            // Up to the end of the last whole sentence.
            let whole = |r: &std::ops::Range<usize>| self.waiting[r.end..].starts_with('\n') || self.waiting[..r.end].ends_with(['.', '!', '?', '…', '"', '”', ')']) && self.waiting[r.end..].starts_with(char::is_whitespace);
            end = end.min(text::sentences(&self.waiting[..end]).into_iter().rev().find(whole).map_or(0, |r| r.end));
        }
        end
    }

    /// Whether one of the words stands in what waits, code aside.
    fn says_a_word(&self, last: bool) -> bool {
        let text = format!("{}{}", self.line, self.waiting);
        let mut r = self.reader.clone();
        let mut lines = text.split('\n').peekable();
        while let Some(l) = lines.next() {
            let part = r.line(l);
            // Behind a backtick that is still open, everything can be code.
            let l = if last || lines.peek().is_some() || part == Part::Code { l } else { &l[..l.find('`').filter(|_| l.matches('`').count() % 2 == 1).unwrap_or(l.len())] };
            let read = comparable(&text::said(l, part));
            if self.plan.words.iter().any(|w| occurrences(&read, w, Edges::Words) > 0) {
                return true;
            }
        }
        false
    }

    /// Keeps count of what is shown, and looks at the offers in it.
    fn follow(&mut self, out: &str) {
        for (i, part) in out.split('\n').enumerate() {
            if i > 0 {
                let line = std::mem::take(&mut self.line);
                self.broken |= self.offers.iter_mut().any(|o| o.line(&line).is_some());
                if !matches!(self.reader.line(&line), Part::Code | Part::Fence) {
                    self.count += line.chars().count() + 1;
                }
            }
            self.line.push_str(part);
        }
        self.broken |= self.offers.iter().any(|o| o.clone().line(&self.line).is_some());
        self.broken |= self.plan.concise && self.count + self.line.chars().count() > CONCISE;
        if self.plan.keep > 0 {
            // Enough to find a phrase that began there.
            self.shown.push_str(out);
            let n = self.shown.chars().count();
            if n > self.plan.keep * 2 + 64 {
                self.shown = self.shown.chars().skip(n - self.plan.keep - 1).collect();
            }
        }
    }
}
