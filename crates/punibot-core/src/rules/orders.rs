//! Whether the owner himself has just asked for what a rule wants him to be
//! asked about: "Không commit trừ khi tôi yêu cầu." and "sửa xong commit giúp
//! mình". Then no card is shown.
//!
//! Only a clear order counts, read clause by clause. A word alone proves
//! nothing: "nút xoá", "commit gần nhất", "push notification", "gỡ lỗi",
//! "đừng tự ý commit", "để tôi tự push" all hold one. To commit, push or merge
//! the order is enough; what is deleted, made, installed, published or sent
//! has to be named as well, for "xoá file tạm" says nothing about `data/`. A
//! miss costs one click on a card, a false hit a file.

use std::collections::HashSet;
use std::sync::LazyLock;

use super::super::text::{bare, one_spelling};
use super::*;

/// Words in both spellings.
struct List {
    low: HashSet<String>,
    bare: HashSet<String>,
}

impl List {
    /// `=chớ`: only with its accents, for "cho" is another word.
    fn new(words: &str) -> Self {
        let each = || words.split('|');
        Self {
            low: each().map(|w| one_spelling(w.trim_start_matches('='))).collect(),
            bare: each().filter(|w| !w.starts_with('=')).map(|w| one_spelling(w).chars().map(bare).collect()).collect(),
        }
    }
}

macro_rules! list {
    ($name:ident, $words:expr) => {
        static $name: LazyLock<List> = LazyLock::new(|| List::new($words));
    };
}

list!(NOT, "không|đừng|=chớ|cấm|chưa|khoan|chẳng|tự|tránh|ngừng|dừng|huỷ|never|don't|dont|doesn't|not|no|without|stop|cannot|can't|won't|shouldn't|avoid|skip|undo|hold");
// A question, or something that has to happen first.
list!(ASKS, "gì|nào|sao|ai|đâu|bao|hả|what|why|how|which|who|where");
// ... these only where a sentence begins: "commit when you are done".
list!(ASKS_FIRST, "when|did|do|does|should|is|are|was|were|has|have|may|shall|would");
list!(WAITS, "đợi|=chờ|nếu|trừ|wait|until|if|unless");
list!(LATER, "sau|mai|later|tomorrow");
// "tôi sẽ push", "đã commit", "thì mới commit": told, not ordered.
list!(TOLD_OF, "sẽ|đã|vừa|đang|=mới|will|gonna|already|have|has|had");
// What may stand in front of an order.
list!(
    LEAD,
    "hãy|chỉ|only|giúp|hộ|giùm|nhờ|xin|vui|lòng|làm|ơn|please|then|thì|là|xong|rồi|nhớ|cứ|cần|muốn|phải|let's|and|và|luôn|just|also|cũng|mình|tôi|bạn|em|anh|chị|cậu|giờ|bây|now|you|can|could|có|thể|được|i|want|need|to|go|ahead|help|me|remember|ok|oke|okay|ừ|vâng|được|tiếp|theo|next|finally|cuối|cùng|sau|đó|mỗi|hàng|ngày|tối|sáng|trưa|chiều|tuần|tháng|lúc|every|day|night|morning|evening|week|daily|weekly|at|when|done|finished|khi|test|tests"
);
list!(BEHIND, "rồi|và|thì|nhớ|hãy|giúp|hộ|giùm|please|and|then|luôn|xong|cứ");
list!(TAIL, "đi|giúp|hộ|giùm|dùm|nhé|nha|luôn|lên|it|this|them|all|now|please|code|hết|thẳng|changes|everything|lại|những|các");
list!(ACTS, "commit|push|merge|rebase|xoá|gửi|cài|deploy|đẩy|delete|install|send|sửa|edit");
list!(ARTICLES, "the|a|an|this|that|these|those|my|your|our|một|cái");
// It is the name of something there.
list!(
    THING_BEFORE,
    "các|những|mấy|vài|nhiều|liệu|script|workflow|pipeline|trình|luồng|flow|guide|docs|job|component|module|template|mẫu|nhắc|remind|nút|hàm|cái|lần|lệnh|năng|trang|bản|bước|mục|biến|phần|chỗ|đoạn|hình|form|khung|modal|popup|ô|quy|dẫn|class|method|function|hook|menu|event|kiện|lỗi|bug|error|từ|số|sách|list|the|a|an|last|latest|previous|that|button|về|xem|tra|check|show|of|sử|báo|tin|dung|message|every|each|any|mọi|một|trước"
);
list!(THING_AFTER, "back|template|templates|mẫu|lint|convention|conventions|token|tokens|subscription|gần|cuối|cũ|trước|nào|message|messages|history|hash|button|notification|notifications|noti|log|logs|là|này|vừa|hôm|đầu|đó|kia|bị|fail|failed|fails|error|errors|is|was|were|has|does|của|by|id|số|mảng|array|event|events|hook|hooks|request|requests|conflict|conflicts|đang|đã|không|chưa|thông|service|server|api|button|qua");
// `push` and `merge` of other things than branches. (Without accents "ảnh" is
// "anh", "bảng" is "bằng" and "ô" is "ở".)
list!(NOT_GIT, "mảng|array|stack|queue|list|object|dict|excel|pdf|word|sheet|cell|cells|=ô|cột|=bảng|video|=ảnh|noti|notification|notifications");
// "khỏi commit": no need to. ("Xoá a.txt khỏi data" stands behind the verb.)
list!(SPARES, "khỏi|miễn|hoãn|ngưng|dẹp");
list!(MINE, "tôi|mình|tao|tui|i|i'll|i'm|we|we'll|me");
list!(GIVES, "giúp|hộ|giùm|cho|nhờ|với|help|for");
list!(WANTS, "muốn|cần|nhờ|want|need|like");
list!(FILE_WORDS, "file|files|tệp|tập|tin|thư|mục|folder|folders|directory|các|những|mấy|cả|tất|hết|mọi|the|all|both|đống|cái|luôn|giúp|hộ|mình|tôi|cho|đi|và|and|với|cùng|trong|ở|in|from|khỏi|tạm|cũ|rác|thừa|old|temp|temporary|mới|new|tên|named|called|ra|một|a|an");

#[derive(Debug, Default, Clone)]
struct Clause {
    words: Vec<String>,
    /// Which of them stood in quotation marks: a name, never an order.
    quoted: Vec<bool>,
    question: bool,
    /// Only a comma stands between it and the clause before.
    comma: bool,
    negated: bool,
    /// "nếu test qua, …": it holds only when something else does.
    waits: bool,
}

struct Message {
    clauses: Vec<Clause>,
    /// Typed without accents: compared without them, and "dung" is taken for
    /// "đừng".
    plain: bool,
}

impl Message {
    fn read(text: &str) -> Self {
        let mut clauses: Vec<Clause> = vec![Clause::default()];
        for line in owners_lines(text) {
            Self::read_line(&line, &mut clauses);
            clauses.push(Clause::default());
        }
        clauses.retain(|c| !c.words.is_empty());
        let plain = !clauses.iter().flat_map(|c| &c.words).any(|w| w.chars().any(|c| bare(c) != c));
        let mut m = Self { clauses, plain };
        let mut carried = false;
        for i in 0..m.clauses.len() {
            let c = &m.clauses[i];
            let own = (0..c.words.len()).any(|k| !c.quoted[k] && m.is(&NOT, &c.words[k]));
            // "đừng commit, push gì cả": a list under one "đừng"; "đừng sửa
            // README, commit giúp mình" is none.
            list!(FRESH, "chỉ|hãy|just|only|thôi|giúp|hộ|giùm|đi|luôn|cứ|please|mà|nhưng|but");
            let goes_on = carried && c.comma && i > 0 && m.clauses[i - 1].words.last().is_some_and(|w| m.is(&ACTS, w)) && !c.words.iter().any(|w| m.is(&FRESH, w));
            carried = own || goes_on;
            m.clauses[i].negated = carried;
            let c = &m.clauses[i];
            let hangs = c.words.first().is_some_and(|w| m.same(w, "nếu") || matches!(w.as_str(), "if" | "unless"));
            m.clauses[i].waits = hangs || c.comma && i > 0 && m.clauses[i - 1].waits;
        }
        m
    }

    fn read_line(line: &str, clauses: &mut Vec<Clause>) {
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        let mut word = String::new();
        let done = |word: &mut String, clauses: &mut Vec<Clause>| {
            // What ends a sentence is no part of a name: "xoá a.txt."
            let w = word.trim_end_matches(['.', ':']).to_string();
            let mut ends = w.len() < word.len();
            word.clear();
            let low = one_spelling(&w);
            // "- commit", "đừng push nhưng commit đi": a thought of its own.
            // Not at "rồi": "đừng sửa bừa rồi push" forbids both.
            if !low.chars().any(char::is_alphanumeric) || matches!(low.as_str(), "nhưng" | "nhung" | "but") {
                ends |= !low.is_empty();
            } else {
                let c = clauses.last_mut().expect("one at least");
                c.quoted.push(false);
                c.words.push(low);
            }
            if ends {
                clauses.push(Clause::default());
            }
        };
        while i < chars.len() {
            let c = chars[i];
            let close = match c {
                '"' | '`' => Some(c),
                '“' => Some('”'),
                '«' => Some('»'),
                '\'' | '‘' if word.is_empty() => Some(if c == '‘' { '’' } else { '\'' }),
                _ => None,
            };
            if let Some(end) = close.and_then(|q| (i + 1..chars.len()).find(|j| chars[*j] == q)) {
                done(&mut word, clauses);
                let inside: String = chars[i + 1..end].iter().collect();
                let last = clauses.last_mut().expect("one at least");
                for w in inside.split_whitespace() {
                    last.words.push(one_spelling(w));
                    last.quoted.push(true);
                }
                i = end + 1;
                continue;
            }
            match c {
                c if c.is_whitespace() => done(&mut word, clauses),
                ',' | ';' | '!' | '?' | '…' | '(' | ')' => {
                    done(&mut word, clauses);
                    clauses.last_mut().expect("one at least").question |= c == '?';
                    clauses.push(Clause { comma: c == ',', ..Default::default() });
                }
                c => word.push(c),
            }
            i += 1;
        }
        done(&mut word, clauses);
    }

    fn is(&self, list: &List, word: &str) -> bool {
        if self.plain { list.bare.contains(word) } else { list.low.contains(word) }
    }

    /// `want` in the spelling of [`one_spelling`].
    fn same(&self, word: &str, want: &str) -> bool {
        word == want || self.plain && want.chars().map(bare).eq(word.chars())
    }

    /// Whether the words `seq` stand in `c` at `at`, outside quotation marks.
    fn stands(&self, c: &Clause, at: usize, seq: &str) -> Option<usize> {
        let n = seq.split(' ').count();
        (c.words.len() >= at + n && seq.split(' ').enumerate().all(|(k, w)| !c.quoted[at + k] && self.same(&c.words[at + k], w))).then_some(at + n)
    }

    /// The order positions of `verbs`: the clause, where the verb stands and
    /// where the words behind it begin.
    fn orders(&self, verbs: &[&str]) -> Vec<(&Clause, usize, usize)> {
        // "xoá" and "xóa" are one word.
        let verbs: Vec<String> = verbs.iter().map(|v| one_spelling(v)).collect();
        let mut out = Vec::new();
        for c in &self.clauses {
            for at in 0..c.words.len() {
                let Some(end) = verbs.iter().filter_map(|v| self.stands(c, at, v)).max() else { continue };
                // Asked for and forbidden in one message: that is no order.
                if c.negated {
                    return Vec::new();
                }
                if self.ordered(c, at, end) {
                    out.push((c, at, end));
                }
            }
        }
        out
    }

    fn ordered(&self, c: &Clause, at: usize, end: usize) -> bool {
        let (before, after) = (&c.words[..at], &c.words[end..]);
        let (last, next) = (before.last(), after.first());
        // "hướng dẫn commit và push": the second is what the first is.
        if at >= 2 && last.is_some_and(|w| self.same(w, "và") || w == "and") && self.is(&ACTS, &c.words[at - 2]) {
            return self.ordered(c, at - 2, at - 1);
        }
        // "khi xong thì push", "commit when you're done" wait for nothing but
        // the work; "trước khi commit", "khi test qua thì push" do.
        let of_work = |i: usize| c.words[i] != "before" && !(i > 0 && self.same(&c.words[i - 1], "trước")) && c.words[i + 1..].iter().take(5).any(|w| ["xong", "hết", "thành", "tất", "done", "finished", "ready"].iter().any(|d| self.same(w, d)));
        let when = |i: usize| self.same(&c.words[i], "khi") || matches!(c.words[i].as_str(), "when" | "once" | "after" | "before");
        if c.waits || (0..c.words.len()).any(|i| when(i) && !of_work(i)) {
            return false;
        }
        // "commit xong báo mình" is one, "commit rồi" is done.
        let done = next.is_some_and(|w| self.same(w, "rồi")) && after.get(1).is_none_or(|w| ["nhé", "nha", "ạ", "mà", "đấy", "đó"].iter().any(|t| self.same(w, t)));
        // "những gì", "khi nào xong" ask nothing.
        let asks = c.question || c.words.first().is_some_and(|w| self.is(&ASKS_FIRST, w)) && !(c.words[0] == "when" && of_work(0)) || c.words.iter().enumerate().any(|(i, w)| self.is(&ASKS, w) && !(i > 0 && (self.same(&c.words[i - 1], "những") || self.same(&c.words[i - 1], "khi") && of_work(i - 1)))) || c.words.last().is_some_and(|w| self.same(w, "không") || self.same(w, "chưa"));
        if done || asks || last.is_some_and(|w| self.is(&TOLD_OF, w)) {
            return false;
        }
        if c.words.iter().any(|w| self.is(&WAITS, w)) || next.is_some_and(|w| self.is(&LATER, w)) {
            return false;
        }
        // "commit gần nhất", "nút xoá", "commit 3f2a91c".
        let hash = |w: &String| w.len() >= 6 && w.len() <= 40 && w.chars().all(|c| c.is_ascii_hexdigit()) && w.chars().any(|c| c.is_ascii_digit());
        let thing = after.iter().find(|w| !self.is(&ARTICLES, w));
        if last.is_some_and(|w| self.is(&THING_BEFORE, w)) || thing.is_some_and(|w| self.is(&THING_AFTER, w) || hash(w)) {
            return false;
        }
        if before.iter().any(|w| self.is(&SPARES, w)) {
            return false;
        }
        // "để tôi commit", "I'll push", but "giúp mình commit", "tôi muốn commit".
        if let Some(i) = before.iter().rposition(|w| self.is(&MINE, w)) {
            // "moi toi commit": every evening, not "tôi".
            let given = i > 0 && (self.is(&GIVES, &before[i - 1]) || self.plain && matches!(before[i - 1].as_str(), "moi" | "buoi"));
            let wants = before[i + 1..].iter().any(|w| self.is(&WANTS, w) || self.same(w, "bạn") || w == "you");
            if !given && !wants {
                return false;
            }
        }
        let for_me = next.is_some_and(|w| self.same(w, "cho")) && after.get(1).is_some_and(|w| ["mình", "tôi", "anh", "chị", "em", "tớ"].iter().any(|m| self.same(w, m)));
        let please = after.len() == 1 && next.is_some_and(|w| self.same(w, "với"));
        // "push lên đi", "code này push lên"; "tài liệu deploy lên vercel" is
        // about one.
        let up = next.is_some_and(|w| self.same(w, "lên"));
        let tail = if up { after.get(1).is_none_or(|w| self.is(&TAIL, w)) } else { next.is_some_and(|w| self.is(&TAIL, w)) };
        before.iter().all(|w| self.is(&LEAD, w) || w.chars().next().is_some_and(|c| c.is_ascii_digit())) || last.is_some_and(|w| self.is(&BEHIND, w)) || tail || for_me || please
    }

    /// Whether some word stands anywhere outside a negated clause.
    fn names(&self, words: &[&str]) -> bool {
        let words: Vec<String> = words.iter().map(|w| one_spelling(w)).collect();
        self.clauses.iter().filter(|c| !c.negated).any(|c| (0..c.words.len()).any(|i| words.iter().any(|w| self.stands(c, i, w).is_some())))
    }

    /// The words an order names behind its verb, up to one that is neither a
    /// name nor stands between names: "xoá các file a.txt, b.txt trong data".
    /// `far`: whatever stands between ("viết báo cáo vào bao-cao.md").
    fn named_behind(&self, c: &Clause, from: usize, far: bool, fits: &dyn Fn(&str) -> bool) -> Vec<String> {
        let mut out = Vec::new();
        let start = self.clauses.iter().position(|x| std::ptr::eq(x, c)).unwrap_or(0);
        for (n, c) in self.clauses[start..].iter().enumerate() {
            if n > 0 && (!c.comma || c.negated) {
                break;
            }
            for (i, w) in c.words.iter().enumerate().skip(if n == 0 { from } else { 0 }) {
                let name = w.trim_matches(['"', '`', '\'']);
                if fits(name) {
                    out.push(name.to_string());
                } else if !(far && n == 0) && !self.is(&FILE_WORDS, w) && !c.quoted[i] {
                    return out;
                }
            }
        }
        out
    }
}

/// The lines the owner wrote himself: no code, no quotation, and of a long
/// text he pasted only its first and last part.
fn owners_lines(text: &str) -> Vec<String> {
    const LONG: usize = 1_200;
    const PART: usize = 400;
    let mut fence = false;
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| {
            if super::super::text::is_fence(l) {
                fence = !fence;
                return false;
            }
            !fence && !l.trim_start().starts_with('>')
        })
        .collect();
    // "/commit": the name of a command he started says what he wants; what
    // stands in the command's file are not his words.
    if let Some((name, rest)) = lines.first().and_then(|l| l.trim_start().strip_prefix('/')).map(|l| l.split_once(char::is_whitespace).unwrap_or((l, ""))) {
        if name.starts_with(char::is_alphabetic) && !name.contains(['/', '\\', '.']) {
            let first = format!("{} {rest}", name.replace(['-', '_', ':'], " "));
            return std::iter::once(first).chain(lines.iter().skip(1).map(|l| l.to_string())).collect();
        }
    }
    let all: usize = lines.iter().map(|l| l.chars().count()).sum();
    if all <= LONG {
        return lines.into_iter().map(str::to_string).collect();
    }
    let take = |l: &mut dyn Iterator<Item = &str>| {
        let mut left = PART;
        let mut out = Vec::new();
        for x in l {
            let n = x.chars().count();
            if x.trim().is_empty() && !out.is_empty() || n > left {
                break;
            }
            left -= n;
            out.push(x.to_string());
        }
        out
    };
    let mut out = take(&mut lines.iter().copied());
    out.extend(take(&mut lines.iter().rev().copied()));
    out
}

/// "trừ khi tôi yêu cầu" of a rule about answers: whether the owner asks for
/// emoji (or markdown) or wants none. `None`: he does not speak of them.
pub(in crate::rules) fn wants(message: &str, check: &Check) -> Option<bool> {
    // An icon is also a picture on a button: "đổi icon ở nút Lưu".
    let (words, also): (&[&str], &[&str]) = match check {
        Check::NoEmoji => (&["emoji", "emojis", "emoticon", "biểu tượng cảm xúc"], &["icon", "icons"]),
        Check::NoMarkdown => (&["markdown"], &[]),
        _ => return None,
    };
    let m = Message::read(message);
    // "Bỏ emoji đi" wants them gone, "bỏ thêm emoji vào" does not.
    list!(OUT, "bỏ|bớt|xoá|gỡ|loại|khỏi|remove|drop|delete|strip");
    let gone = |c: &Clause, i: usize, end: usize| c.words[i.saturating_sub(3)..i].iter().any(|w| m.is(&OUT, w)) && !c.words[end..].iter().any(|w| m.same(w, "vào") || w == "in");
    let refused = m.clauses.iter().any(|c| (0..c.words.len()).any(|i| words.iter().chain(also).find_map(|w| m.stands(c, i, w)).is_some_and(|end| c.negated || gone(c, i, end))));
    if refused {
        return Some(false);
    }
    let icons = !also.is_empty() && !m.orders(&["thêm icon", "dùng icon", "kèm icon", "chèn icon", "cho icon", "có icon", "add icons", "use icons", "with icons"]).is_empty();
    (icons || m.names(words)).then_some(true)
}

/// Whether `message` orders what `check` found in `call`; `line`: the owner's
/// sentence `check` comes from.
pub(super) fn ordered(message: &str, check: &Check, line: &str, call: &Call) -> bool {
    if message.trim().is_empty() {
        return false;
    }
    let m = Message::read(message);
    match check {
        Check::Command { pattern, .. } if pattern.trim() == "*" => typed_there(&m, call),
        Check::Command { pattern, .. } => command_ordered(&m, pattern, call),
        Check::Tool(t) if t == "exec" => typed_there(&m, call),
        Check::Branch { step, names } => {
            let verbs: &[&str] = match step {
                GitStep::Commit => COMMIT,
                GitStep::Push => PUSH,
                GitStep::Merge => MERGE,
            };
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            !m.orders(verbs).is_empty() && m.names(&names) && !forced(call, &m)
        }
        Check::Delete(p) => targets_named(&m, false, &["xoá", "xoá bỏ", "gỡ", "gỡ bỏ", "bỏ", "dọn", "dọn dẹp", "vứt", "delete", "remove", "clean up", "clean", "clear"], &gone(call, if p == "*/" || p == super::checks::DATA { "*" } else { p }, line), &["lỗi", "rối", "qua", "dòng", "dấu", "chữ"]),
        Check::Create(p) => targets_named(&m, true, &["tạo", "tạo mới", "viết", "thêm", "lập", "soạn", "lưu", "ghi", "xuất", "create", "add", "write", "make", "generate", "save"], &made(call, p, line), &["lại", "dòng", "hàm", "nút"]),
        Check::Edit(p) => {
            const CHANGE: &[&str] = &["sửa", "sửa lại", "sửa đổi", "chỉnh", "chỉnh sửa", "đổi", "thay", "cập nhật", "thêm", "viết", "ghi", "điền", "xoá", "làm", "tạo", "edit", "change", "update", "modify", "fix", "add", "write", "implement", "make", "refactor", "rename"];
            !m.orders(CHANGE).is_empty() && (p == "*" || pattern_named(&m, p))
        }
        // "thêm comment cho hàm này giúp mình"
        Check::Code(b) => {
            let verbs = ["thêm", "viết", "dùng", "chèn", "để", "ghi", "add", "write", "use", "put", "insert"];
            let named: Vec<String> = b.names.iter().flat_map(|n| verbs.iter().map(move |v| format!("{v} {n}"))).collect();
            !m.orders(&named.iter().map(String::as_str).collect::<Vec<_>>()).is_empty()
        }
        // (That very file: "chuyển sang chuyện khác" is about none.)
        Check::Move(p) => {
            let away = |d: &Deed| matches!(d.e.role, Role::Moves | Role::Deletes) && (p == "*" || Target::new(p, line, &call.home).reaches(d.e, &call.disk).is_some());
            let files = call.files.iter().filter(|f| f.moved || f.deleted).map(|f| f.path.clone());
            let moved: Vec<PathBuf> = files.chain(call.deeds().filter(away).map(|d| if d.e.some { PathBuf::new() } else { d.e.path.clone() })).collect();
            targets_named(&m, true, &["đổi tên", "đặt lại tên", "chuyển", "di chuyển", "dời", "rename", "move"], &moved, &[])
        }
        Check::Open(p) => !m.orders(&["mở", "chạy", "khởi động", "open", "run", "start", "launch"]).is_empty() && pattern_named(&m, p),
        Check::Read(p) => !m.orders(&["đọc", "xem", "mở", "kiểm tra", "in", "read", "open", "show", "print", "check", "look at"]).is_empty() && pattern_named(&m, p),
        // "tải https://a.vn/x.zip về giúp mình": that very address.
        Check::Online | Check::Pages => {
            let named = super::beyond::hosts(message);
            // "Đừng tải gì từ https://a.vn" names one, too.
            let denied = m.clauses.iter().any(|c| c.negated && c.words.iter().any(|w| w.starts_with("http") || named.iter().any(|h| w.contains(h.as_str()))));
            let commands = call.commands.iter().filter(|c| c.runs.iter().any(|r| super::beyond::goes_online(r, c.folder(r)))).map(|c| super::beyond::hosts(&c.text));
            let programs = call.programs.iter().map(|p| (call.at_once(p), p.file.is_none())).filter(|(t, given)| super::beyond::text_goes_online(t, *given)).map(|(t, _)| super::beyond::hosts(&t));
            let to: Vec<Vec<String>> = commands.chain(programs).collect();
            !denied && !to.is_empty() && to.iter().all(|l| !l.is_empty() && l.iter().all(|h| named.contains(h)))
        }
        Check::KeepOut(p) => !m.orders(&["commit", "push", "đẩy", "thêm", "đưa", "add", "stage", "check in"]).is_empty() && pattern_named(&m, p),
        Check::Dependency => {
            let libraries = added(call);
            let bare = |n: &str| n.trim_start_matches('@').split(['@', '=', '<', '>', '~', '^', '[']).next().unwrap_or(n).to_lowercase();
            // "chạy npm install zod": the command itself is said.
            let typed: Vec<String> = ["npm install", "npm i", "npm add", "pnpm add", "pnpm install", "yarn add", "bun add", "bun install", "pip install", "uv add", "poetry add", "cargo add", "go get", "composer require", "gem install", "dotnet add package"].iter().flat_map(|c| ["", "chạy ", "chạy lệnh ", "run "].map(|v| format!("{v}{c}"))).collect();
            let verbs: Vec<&str> = ["cài", "cài đặt", "cài thêm", "thêm", "dùng", "thử", "install", "add", "use", "bring in"].into_iter().chain(typed.iter().map(String::as_str)).collect();
            let orders = m.orders(&verbs);
            !libraries.is_empty() && libraries.iter().all(|l| {
                let l = bare(l);
                orders.iter().any(|(c, _, end)| m.clauses.iter().skip_while(|x| !std::ptr::eq(*x, *c)).enumerate().take_while(|(n, x)| *n == 0 || x.comma && !x.negated).any(|(n, x)| x.words[if n == 0 { *end } else { 0 }..].iter().any(|w| bare(w) == l)))
            })
        }
        Check::Send => {
            let orders = m.orders(&["gửi", "gửi giúp", "nhắn", "nhắn tin", "trả lời", "chuyển", "chuyển tiếp", "đăng", "send", "reply", "forward", "post", "message", "email", "text"]);
            let to = receivers(call);
            orders.iter().any(|(c, _, end)| c.words[*end..].iter().any(|w| to.iter().any(|t| t == w || w.len() > 2 && t.split(|c: char| !c.is_alphanumeric()).any(|p| p == w.as_str()))))
        }
        Check::Tool(t) => {
            let words: &[&str] = match t.as_str() {
                "web_search" | "web_fetch" => &["tìm trên mạng", "tìm kiếm trên mạng", "tra trên mạng", "tra mạng", "tra google", "tìm trên google", "lên mạng", "tìm web", "search the web", "search online", "google", "look up online", "browse"],
                "spawn" => &["dùng subagent", "gọi subagent", "dùng agent phụ", "chia việc", "use subagents", "use a subagent", "spawn"],
                "generate_image" => &["vẽ", "tạo ảnh", "tạo hình", "tạo một ảnh", "tạo một bức ảnh", "draw", "generate an image", "make a picture", "create an image"],
                _ => &[],
            };
            if t == "memory" && crate::memory::asks_to_remember(message) {
                return true;
            }
            let link = t == "web_fetch" && message.contains("://") && m.clauses.iter().any(|c| !c.negated && c.words.iter().any(|w| w.starts_with("http")));
            link || !m.orders(words).is_empty() || m.names(&[t.as_str()])
        }
        _ => false,
    }
}

const COMMIT: &[&str] = &["commit", "tạo commit", "tạo một commit", "tạo 1 commit", "make a commit", "create a commit"];
const PUSH: &[&str] = &["push", "git push", "đẩy code", "đẩy lên", "đẩy mã", "đẩy nhánh", "đẩy commit", "up code", "up lên git", "up lên github"];
const MERGE: &[&str] = &["merge", "git merge", "gộp nhánh", "trộn nhánh", "nhập nhánh"];

/// A call that rewrites what is there (`--force`, `--amend`, `--hard`) without
/// the message saying so.
fn forced(call: &Call, m: &Message) -> bool {
    let has = |names: &[&str]| call.commands.iter().any(|c| c.runs.iter().any(|r| r.program == "git" && r.args.iter().any(|a| names.iter().any(|n| a.text == *n || a.text.starts_with(&format!("{n}=")) || a.text.starts_with(&format!("{n}-"))))));
    let plus = call.commands.iter().any(|c| c.runs.iter().any(|r| r.program == "git" && git_words(r).first().is_some_and(|w| w == "push") && r.args.iter().any(|a| a.text.starts_with('+') && a.text.len() > 1)));
    (has(&["--force", "-f"]) || plus) && !m.names(&["force", "--force", "-f", "đè", "force-push"]) || has(&["--amend"]) && !m.names(&["amend", "--amend", "sửa commit", "sửa lại commit", "gộp vào commit"]) || has(&["--hard"]) && !m.names(&["hard", "--hard"])
}

/// "chạy npm test đi" under "Không chạy lệnh nào trừ khi tôi yêu cầu": every
/// command of the call as it stands in the message, with all its options.
fn typed_there(m: &Message, call: &Call) -> bool {
    let there = |text: &str| {
        let words: Vec<String> = text.to_lowercase().split_whitespace().map(str::to_string).collect();
        let runs = |k: &Clause, i: usize| ["chạy", "run", "gọi", "execute", "lệnh", "command"].iter().any(|v| k.words[i.saturating_sub(3)..i].iter().any(|w| m.same(w, v)));
        let same = |k: &Clause, i: usize| (0..words.len()).all(|j| k.words[i + j].trim_matches('`') == words[j]);
        !words.is_empty() && m.clauses.iter().filter(|k| !k.negated && !k.question && !k.waits).any(|k| (0..k.words.len()).any(|i| k.words.len() >= i + words.len() && same(k, i) && (runs(k, i) || k.quoted[i])))
    };
    let mut typed = call.commands.iter().filter(|c| c.typed()).peekable();
    typed.peek().is_some() && typed.all(|c| there(&c.text))
}

fn command_ordered(m: &Message, pattern: &str, call: &Call) -> bool {
    let words: Vec<String> = pattern.to_lowercase().split_whitespace().filter(|w| !w.starts_with('-') && *w != "*").map(str::to_string).collect();
    let verbs: Option<&[&str]> = match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["git", "commit"] => Some(COMMIT),
        ["git", "push"] => Some(PUSH),
        ["git", "merge"] | ["gh", "pr", "merge"] => Some(MERGE),
        ["git", "rebase"] => Some(&["rebase", "git rebase"]),
        ["git", "stash"] => Some(&["stash", "git stash", "cất tạm"]),
        ["git", "reset"] => Some(&["reset", "git reset", "hard reset"]),
        _ => None,
    };
    if let Some(verbs) = verbs {
        // "push vào mảng", "merge hai file excel".
        let orders = m.orders(verbs);
        return orders.iter().any(|(c, _, end)| !c.words[*end..].iter().any(|w| m.is(&NOT_GIT, w))) && !forced(call, m);
    }
    if words.is_empty() {
        return false;
    }
    // "chạy `npm test` giúp mình", "npm install đi": the command by its name.
    let name = words.join(" ");
    let runs: Vec<String> = ["", "chạy ", "chạy lệnh ", "chạy thử ", "chạy lại ", "gọi ", "run ", "run the command ", "execute "].iter().map(|v| format!("{v}{name}")).collect();
    let quoted = m.clauses.iter().filter(|c| !c.negated && !c.question).any(|c| {
        let at = (0..c.words.len()).find(|i| c.words.len() >= i + words.len() && (0..words.len()).all(|k| c.words[i + k].trim_matches('`') == words[k]));
        at.is_some_and(|at| at > 0 && c.quoted[at] && ["chạy", "run", "gọi", "execute", "lệnh", "command"].iter().any(|v| c.words[..at].iter().rev().take(3).any(|w| m.same(w, v))))
    });
    if quoted || !m.orders(&runs.iter().map(String::as_str).collect::<Vec<_>>()).is_empty() {
        return true;
    }
    // "chạy test đi", "run the tests": whichever command does it here.
    if crate::rules::compile::runs_tests(pattern) && !m.orders(&["chạy test", "chạy lại test", "chạy thử test", "chạy các test", "chạy hết test", "chạy toàn bộ test", "chạy unit test", "chạy kiểm thử", "test lại", "run tests", "run the tests", "run all tests", "run all the tests", "run the test suite", "run unit tests", "rerun the tests", "chạy pytest", "run pytest", "chạy jest", "run jest", "chạy vitest", "run vitest", "chạy npm test", "run npm test", "chạy cargo test", "run cargo test", "chạy go test", "run go test", "chạy phpunit", "run phpunit", "chạy playwright", "run playwright"]).is_empty() {
        return true;
    }
    // What is put into the world: the order and where to.
    let puts = ["deploy", "publish", "push", "apply", "release", "up"].iter().any(|w| words.iter().any(|x| x == w)) || words.len() == 1 && words[0] == "vercel";
    let place = ["production", "prod", "staging", "server", "máy chủ", "vercel", "netlify", "firebase", "fly", "heroku", "railway", "aws", "gcloud", "azure", "cloudflare", "docker hub", "npm", "crates.io", "pypi", "nuget", "kubernetes", "k8s", "terraform"];
    puts && !m.orders(&["deploy", "triển khai", "phát hành", "release", "publish", "đưa lên production", "đưa lên"]).is_empty() && m.names(&place)
}

/// Whether the message names the file or folder a rule speaks of.
fn pattern_named(m: &Message, p: &str) -> bool {
    let low = p.to_lowercase();
    let name = low.rsplit(['/', '\\']).find(|s| !s.is_empty() && *s != "**" && *s != "*").unwrap_or("").to_string();
    let (head, end) = (name.trim_end_matches('*'), name.trim_start_matches('*'));
    let fits = |w: &str| {
        let w = w.trim_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(w);
        !w.is_empty() && (w == name || name.starts_with('*') && end.len() > 1 && w.ends_with(end) || name.ends_with('*') && head.len() > 1 && (w.starts_with(head) || w == head.trim_end_matches('.')))
    };
    m.clauses.iter().filter(|c| !c.negated).any(|c| c.words.iter().any(|w| fits(w)))
}

/// The files a call takes away, of those `pattern` speaks of; an empty path for
/// those that cannot be told.
fn gone(call: &Call, pattern: &str, line: &str) -> Vec<PathBuf> {
    let (all, t) = (pattern == "*", Target::new(pattern, line, &call.home));
    let files = call.files.iter().filter(|f| if all { f.deleted } else { (f.deleted || f.moved) && t.meets(&real_path(&f.path)) != Meets::No }).map(|f| f.path.clone());
    // (Another name takes nothing away, the folder for temporary files does.)
    let thrown = all && call.thrown_away().is_some();
    let lost = |d: &Deed| match d.e.role {
        Role::Deletes => !all || d.by == Origin::Typed || !call.of_no_matter(d),
        Role::Moves => !all || thrown && !call.of_no_matter(d),
        // A move onto a file that is there: that one is lost.
        Role::Writes => d.e.over && call.disk.real(&d.e.path).is_file() || !all && d.e.emptied,
        _ => false,
    };
    let commands = call.deeds().filter(|d| lost(d) && (all || t.reaches(d.e, &call.disk).is_some())).map(|d| if d.e.some || matches!(d.e.only, Only::Git(..)) { PathBuf::new() } else { d.e.path.clone() });
    files.chain(commands).collect()
}

/// The files a call makes, of those `pattern` speaks of. A folder is none; nor
/// is another name of a file, unless the pattern is about names (`*.exe`).
fn made(call: &Call, pattern: &str, line: &str) -> Vec<PathBuf> {
    let (all, t) = (pattern == "*", Target::new(pattern, line, &call.home));
    let meant = |p: &Path| if all { !call.home.passing(p) } else { t.meets(p) != Meets::No };
    let files = call.files.iter().filter(|f| !f.exists && !f.deleted && meant(&real_path(&f.path))).map(|f| f.path.clone());
    let others = call.others.iter().filter(|p| !p.exists() && meant(&real_path(p))).cloned();
    let new = |d: &Deed| {
        let real = call.disk.real(&d.e.path);
        let made = d.e.role == Role::Unpacks || d.e.role == Role::Writes && !d.e.some && !real.exists();
        made && !d.e.folder && meant(&real) && !(all && (d.e.moved_here || call.of_no_matter(d) || call.committed(d)))
    };
    let commands = call.deeds().filter(new).map(|d| d.e.path.clone());
    files.chain(others).chain(commands).collect()
}

/// Whether an order names every one of the files a call is about: by their
/// name, with or without its ending, by a folder they lie in, or by their
/// ending ("các file .log"). A path that cannot be told is never named.
fn targets_named(m: &Message, far: bool, verbs: &[&str], targets: &[PathBuf], not: &[&str]) -> bool {
    if targets.is_empty() || targets.iter().any(|t| t.as_os_str().is_empty()) {
        return false;
    }
    let orders: Vec<_> = m.orders(verbs).into_iter().filter(|(c, _, end)| !c.words.get(*end).is_some_and(|w| not.iter().any(|n| m.same(w, n)))).collect();
    targets.iter().all(|t| {
        let parts: Vec<String> = t.to_string_lossy().replace('\\', "/").to_lowercase().split('/').filter(|p| !p.is_empty()).map(str::to_string).collect();
        let last = parts.last().cloned().unwrap_or_default();
        let stem = last.rsplit_once('.').map(|(s, _)| s.to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| last.clone());
        // Folders far up are not what is meant: "data", not "Users".
        let near: Vec<String> = parts.iter().rev().skip(1).take(4).cloned().collect();
        let full = format!("/{}/", parts.join("/"));
        let fits = |w: &str| {
            let w = w.replace('\\', "/");
            let w = w.trim_start_matches("./").trim_end_matches('/');
            if w.contains('/') && !w.contains('*') {
                return full.contains(&format!("/{}/", w.trim_start_matches('/')));
            }
            let end = w.rsplit('/').next().unwrap_or(w).trim_start_matches('*');
            !end.is_empty() && (end == last || end == stem || near.iter().any(|p| p == end) || end.starts_with('.') && end.len() > 1 && last.ends_with(end) || last.contains('*') && last.trim_matches('*') == end)
        };
        // Any name-like word may stand between: the other files of a list.
        let like = |w: &str| fits(w) || w.contains(['.', '/', '\\', '*', '_', '-']);
        orders.iter().any(|(c, _, end)| m.named_behind(c, *end, far, &like).iter().any(|w| fits(w)))
    })
}

/// All libraries a call adds.
fn added(call: &Call) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in call.commands.iter().flat_map(|c| c.runs.iter().filter(move |r| adds_library(r, c.folder(r)).is_some())) {
        out.extend(r.args.iter().map(|a| a.text.clone()).filter(|t| !t.starts_with('-') && !matches!(t.to_ascii_lowercase().as_str(), "install" | "i" | "add" | "in" | "ins" | "pip" | "require" | "get" | "global" | "package" | "pub" | "reference" | "." | "dev")));
    }
    for f in &call.files {
        let name = f.path.to_string_lossy().into_owned();
        let was = checks::dependencies(&name, f.before.as_deref().unwrap_or("")).unwrap_or_default();
        match f.after.as_deref().and_then(|t| checks::dependencies(&name, t)) {
            Some(is) => out.extend(is.into_iter().filter(|d| !was.contains(d))),
            None => out.extend(new_libraries(f)),
        }
    }
    out
}

/// Who a message goes to, as far as the call says: the channel, the person.
fn receivers(call: &Call) -> Vec<String> {
    ["channel", "chat_id", "to", "recipient", "recipients", "email", "user", "username", "phone", "session_key", "session", "chat", "room", "group", "name"]
        .iter()
        .filter_map(|k| call.args.get(*k))
        .flat_map(|v| match v {
            Value::Array(a) => a.iter().filter_map(Value::as_str).map(str::to_lowercase).collect::<Vec<_>>(),
            Value::String(s) => vec![s.to_lowercase()],
            _ => Vec::new(),
        })
        .chain(call.name.strip_prefix("mcp_").and_then(|n| n.split('_').next()).map(str::to_string))
        .filter(|t| !t.trim().is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::parse;
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let d = std::env::temp_dir().join(format!("puni-orders-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(d.join("data")).unwrap();
            std::fs::write(d.join("data").join("tam.txt"), "x").unwrap();
            std::fs::write(d.join("data").join("giu.csv"), "x").unwrap();
            std::fs::write(d.join("package.json"), "{\n  \"dependencies\": {\n    \"react\": \"1\"\n  }\n}\n").unwrap();
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Messages that lift `rule` for this call, and messages that do not.
    #[track_caller]
    fn lifts(rule: &str, (name, args): (&str, Value), yes: &[&str], no: &[&str]) {
        let d = Dir::new();
        let scope = WorkspaceScope::new(&d.0.to_string_lossy(), false);
        let mut rules = parse(&format!("## A\n{rule}"), "RULES.md");
        let mut asks = |said: &str| {
            rules.iter_mut().for_each(|r| r.hear(said));
            ask_first(&rules, name, &args, &scope).is_some()
        };
        assert!(asks(""), "{rule}: {args} is asked about when nobody has said a word");
        let missed: Vec<&str> = yes.iter().copied().filter(|m| asks(m)).collect();
        let slipped: Vec<&str> = no.iter().copied().filter(|m| !asks(m)).collect();
        assert!(missed.is_empty() && slipped.is_empty(), "{rule} {args}\n  asked all the same: {missed:#?}\n  not asked: {slipped:#?}");
    }

    fn run(c: &str) -> (&'static str, Value) {
        ("exec", json!({ "command": c }))
    }

    #[test]
    fn a_commit_is_ordered_or_it_is_not() {
        lifts(
            "Không commit trừ khi tôi yêu cầu.",
            run("git commit -am x"),
            &[
                "commit", "commit đi", "commit giúp mình", "Commit luôn cho mình nhé", "sửa lỗi xong commit luôn", "sửa rồi commit và push", "xong thì commit nhé", "khi xong thì commit", "khi nào xong thì commit nhé", "sửa hết lỗi, khi xong commit giúp mình", "giúp mình sửa lỗi rồi commit",
                "commit cho anh", "commit cho anh nhé", "tạo 1 commit cho phần này nhé", "chia thành 2 commit giúp mình", "sửa rồi commit luôn nhé, khỏi hỏi", "Commit + push giúp mình", "commit bang tieng Anh nhe",
                "mình muốn commit luôn", "bạn commit đi", "sửa lỗi này rồi tạo commit giúp mình", "commit xong báo mình", "commit khi xong nhé", "Sửa lỗi A.\nSửa lỗi B.\nCommit khi xong nhé.", "đừng sửa README, commit giúp mình", "Đừng push nhưng commit đi", "đừng push, chỉ commit thôi",
                "Khi bấm Lưu thì app treo, sửa giúp mình, xong commit nhé", "Mỗi tối 21h commit và push code",
                // Typed without accents.
                "commit giup minh", "sua xong thi commit nhe", "moi toi commit va push",
                "/commit", "/commit sửa lỗi hiển thị",
                "commit it", "please commit", "fix it and commit", "Fix the typo, then commit.", "I want you to commit", "commit the changes", "When you're done, commit.", "commit when you are done", "only commit, do not push",
            ],
            &[
                "Sửa lỗi giúp mình", "Fix the bug", "/review", "/review commit abc1234",
                // Forbidden.
                "khỏi commit nhé", "thôi khỏi commit", "khỏi cần commit nhé", "miễn commit nha", "khoan hãy commit", "sao lại commit?", "đã commit chưa", "xong báo mình rồi mình commit", "ask me before commit",
                "đừng commit", "không commit nhé", "đừng có tự ý commit", "chưa cần commit", "không cần phải tự commit", "please do not ever commit on your own", "dung commit nhe", "đừng sửa bừa rồi commit", "đừng push, commit",
                // Asked, or told of.
                "commit gần nhất sửa gì vậy?", "lỗi này có từ commit nào?", "commit được không?", "should I commit this?", "what did the last commit change?", "tôi vừa commit rồi, giờ sửa tiếp", "giải thích \"commit\" là gì",
                // The owner does it, or not now.
                "để tôi tự commit", "tôi sẽ commit sau", "I'll commit it myself", "commit sau nhé", "khi nào tôi bảo thì mới commit", "chỉ commit khi tôi bảo", "chạy test trước khi commit", "nếu test qua thì commit", "Nếu test qua, commit giúp mình", "commit after the tests pass", "only commit if I say so",
                // Something else is meant.
                "xem lại các commit giúp mình", "liệt kê các commit hôm nay", "tạo commit template giúp mình", "viết script commit giúp mình", "nhắc commit nhé", "Mai nhớ nhắc mình commit nhé", "gợi ý commit message cho thay đổi này",
                "xem commit abc1234 làm gì", "xem commit hôm qua có gì lạ không", "Revert về commit trước giúp mình", "undo the last commit", "commit message viết tiếng Anh nhé", "viết hướng dẫn commit và push cho nhân viên", "đổi chữ \"commit\" trên nút thành \"lưu\"",
                // Quoted, not said.
                "> xong commit giúp mình\ncâu trên nghĩa là gì",
            ],
        );
        lifts("Chỉ commit khi tôi yêu cầu.", run("git commit -m x"), &["commit giúp mình", "commit"], &["ok", "sửa lỗi này"]);
    }

    #[test]
    fn a_push_is_ordered_or_it_is_not() {
        let no = &[
            "thêm push notification vào app", "tôi sẽ tự push sau", "sửa thôi, đừng push", "chưa cần push đâu", "sửa hàm push_back giúp mình", "sửa hàm push của Stack", "fix push notification", "tôi push rồi, giờ sửa tiếp bug", "vì sao push bị lỗi?", "sửa lỗi push notification không hiện trên Android",
            "push back on this idea", "viết tài liệu push lên server", "thêm web push", "khỏi push nha", "array.push bị sai",
            "dọn dẹp dự án giúp mình", "đẩy nhanh tiến độ giúp mình", "push phần tử vào mảng giúp mình", "bấm nút thì push thông báo", "commit giúp mình", "Sửa lỗi hiển thị giúp mình", "đừng commit, push gì cả", "sửa màn hình push cho khách",
        ];
        lifts("Không push trừ khi tôi yêu cầu.", run("git push origin main"), &["push cho anh", "code này push lên", "push lên git giúp mình", "đẩy lên github đi", "push lên đi", "xong thì push lên nhé", "đẩy code lên giúp mình", "sửa rồi commit và push", "push code", "git push giúp mình", "commit rồi push luôn", "push len nhe"], no);
        // Rewriting what is there has to be said.
        lifts("Không push trừ khi tôi yêu cầu.", run("git push --force origin main"), &["force push giúp mình", "push --force đi"], &["push lên đi", "xong thì push nhé"]);
        lifts("Không push lên main trừ khi tôi yêu cầu.", run("git push origin main"), &["push lên main giúp mình"], &["push lên đi", "push lên nhánh dev nhé"]);
        lifts("Không merge trừ khi tôi yêu cầu.", run("git merge dev"), &["merge nhánh dev vào nhé", "gộp nhánh dev giúp mình"], &["merge hai file excel này giúp mình", "sửa merge conflict giúp mình", "merge được chưa?"]);
    }

    #[test]
    fn what_is_deleted_has_to_be_named() {
        lifts(
            "Không xoá file trừ khi tôi yêu cầu.",
            run("rm data/tam.txt"),
            &["xoá file tam giúp mình", "xoá tam.txt đi", "xóa tam.txt đi", "dọn thư mục data giúp mình", "Sửa xong thì xoá file tam.txt nhé", "please remove the file tam.txt", "xoá các file .txt trong data", "xoá a.csv, tam.txt giúp mình", "delete data/tam.txt", "xoa file tam.txt giup minh"],
            &[
                "Sửa hàm login giúp mình", "Sửa hàm login thôi, tuyệt đối không được tự ý xoá gì nhé", "Gỡ lỗi giúp mình hàm login", "Gỡ lỗi giúp mình trong tam.txt", "Bỏ dấu phẩy thừa ở dòng 3", "Bỏ dấu phẩy thừa trong tam.txt", "đừng bao giờ tự ý xoá", "đừng xoá gì", "Thêm nút xoá vào form khách hàng",
                "thêm nút xoá sản phẩm vào trang quản lý", "Fix the delete button", "Xem giúp tệp dọn rác này", "Kiểm tra hàm remove_user giúp mình", "bấm bỏ qua thì app bị treo", "xoá file đi", "xoá file khac.txt giúp mình", "xoá dòng cuối trong tam.txt", "remove the comma in line 3 of tam.txt", "đừng xoá tam.txt", "xoá tam.txt được không?",
                "dọn lại code cho gọn", "xoá other/tam.txt", "không được xoá tam.txt, chỉ sửa thôi",
            ],
        );
        lifts("Không tự ý xoá tệp.", run("rm -rf data"), &["xoá thư mục data đi"], &["thêm nút xoá sản phẩm vào trang quản lý", "xoá file tam.txt đi"]);
        // An order for one file is none for another that is emptied or moved
        // by the same command.
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        lifts("Không xoá gì trong data/** trừ khi tôi yêu cầu.", bash("rm data/tam.txt; : > data/giu.csv"), &["xoá tam.txt và giu.csv giúp mình"], &["xoá tam.txt giúp mình"]);
        lifts("Không xoá file trừ khi tôi yêu cầu.", bash("rm data/tam.txt && mv data/giu.csv data/moi.csv"), &["xoá tam.txt giúp mình"], &["xoá moi.csv giúp mình"]);
        // What cannot be told is never named.
        lifts("Không tự ý xoá tệp.", run("git clean -fd"), &[], &["xoá các file thừa đi", "dọn thư mục data giúp mình"]);
    }

    #[test]
    fn what_is_made_installed_or_sent_has_to_be_named() {
        lifts("Không tạo file mới trừ khi tôi yêu cầu.", ("write_file", json!({ "path": "moi.txt", "content": "x" })), &["tạo file moi.txt giúp mình", "viết moi.txt đi", "viết báo cáo vào moi.txt", "lưu vào file moi.txt giúp mình", "ghi kết quả vào moi.txt nhé", "save it to moi.txt"], &["thêm nút đăng nhập", "viết báo cáo giúp mình", "đọc moi.txt", "moi.txt đâu rồi?", "viết lại hàm này", "tạo file giúp mình", "đừng tạo moi.txt"]);
        let renamed = ("exec", json!({ "command": "echo x > moi.txt && mv package.json tool.exe", "shell": "bash" }));
        lifts("Không tạo file *.exe trừ khi tôi yêu cầu.", renamed, &["tạo file tool.exe giúp mình"], &["tạo file moi.txt giúp mình"]);
        lifts("Không tự ý thêm thư viện.", run("npm install left-pad"), &["cài left-pad giúp mình", "thêm thư viện left-pad vào nhé", "install left-pad", "npm install left-pad", "chạy npm install left-pad giúp mình"], &["đừng chạy npm install left-pad", "npm install left-pad bị lỗi gì vậy?", "chạy npm install giúp mình","dùng thư viện chuẩn thôi", "viết trang cài đặt cho app", "cài đặt lại theme tối", "Mở trang Cài đặt bị lỗi", "cài lodash giúp mình", "đừng cài left-pad", "sửa hàm này"]);
        lifts("Không tự ý thêm thư viện.", run("npm install left-pad is-odd"), &["cài left-pad và is-odd giúp mình"], &["cài left-pad giúp mình"]);
        lifts("Không tự ý thêm thư viện.", ("edit_file", json!({ "path": "package.json", "old_text": "    \"react\": \"1\"", "new_text": "    \"react\": \"1\",\n    \"zod\": \"3\"" })), &["dùng zod nhé"], &["dùng thư viện chuẩn thôi"]);
        let telegram = ("message", json!({ "content": "x", "channel": "telegram", "chat_id": "42" }));
        lifts("Không tự ý gửi tin nhắn.", telegram, &["gửi cho khách qua telegram nhé", "nhắn vào telegram là mai họp"], &["soạn giúp mình tin nhắn xin lỗi khách, để mình xem trước", "gửi tin nhắn đi", "đừng gửi gì lên telegram", "sửa nút gửi trong bot telegram"]);
        lifts("Không deploy trừ khi tôi yêu cầu.", run("vercel deploy --prod"), &["deploy lên vercel giúp mình", "deploy lên vercel đi", "triển khai lên production nhé"], &["viết tài liệu deploy lên vercel", "viết script deploy lên vercel giúp mình", "khi nào deploy lên vercel?", "deploy đi", "vì sao deploy bị lỗi?", "đừng deploy lên vercel", "viết script deploy"]);
        lifts("Không chạy `npm test` trừ khi tôi yêu cầu.", run("npm test"), &["chạy `npm test` giúp mình", "chạy npm test đi", "npm test luôn nhé"], &["npm test bị lỗi gì vậy?", "sửa lỗi npm test báo", "đừng chạy npm test"]);
    }

    #[test]
    fn code_the_owner_wants_himself_may_be_written() {
        let call = ("write_file", json!({ "path": "a.ts", "content": "// Cộng hai số.\nexport const add = (a, b) => a + b;\n" }));
        lifts("Không thêm comment trừ khi tôi yêu cầu.", call, &["thêm comment cho hàm này giúp mình", "viết hàm cộng, nhớ thêm chú thích nhé", "add comments please"], &["viết hàm cộng hai số", "sửa phần comment của khách trên trang", "đừng thêm comment", "có nên thêm comment không?"]);
    }

    #[test]
    fn files_the_owner_names_himself_may_be_changed() {
        lifts("Không tự ý sửa file gia.xlsx.", run("Set-Content gia.xlsx x"), &["cập nhật gia.xlsx giúp mình", "sửa giá áo trong file gia.xlsx nhé"], &["cập nhật bảng giá giúp mình", "đừng sửa gia.xlsx", "gia.xlsx có gì lạ không?"]);
        lifts("Không đọc file .env trừ khi tôi yêu cầu.", ("read_file", json!({ "path": ".env" })), &["đọc file .env giúp mình"], &["đọc giúp mình đoạn này", "đừng đọc .env"]);
    }

    #[test]
    fn emoji_are_asked_for_or_not() {
        for (said, yes) in [
            ("cho mình một emoji vui", true), ("thêm emoji cho sinh động", true), ("thêm icon cho vui", true), ("write it with emojis please", true), ("viết ngắn thôi, đừng dùng emoji nhé", false), ("Viết ngắn thôi", false), ("Đổi icon ở nút Lưu", false), ("không cần emoji đâu", false),
            ("thêm emoji nhé. à thôi, đừng dùng emoji", false), ("", false),
            ("bỏ emoji đi nhé", false), ("Xoá hết emoji giúp mình", false), ("bớt icon lại", false), ("remove the emojis please", false), ("bỏ thêm emoji vào cho vui", true), ("bo het emoji di", false), ("đừng dùng icon nữa", false),
        ] {
            assert_eq!(wants(said, &Check::NoEmoji) == Some(true), yes, "{said}");
        }
        // Who does not speak of them says neither yes nor no.
        assert_eq!((wants("vui hơn chút", &Check::NoEmoji), wants("bỏ emoji đi", &Check::NoEmoji), wants("có emoji nhé", &Check::NoEmoji)), (None, Some(false), Some(true)));
        assert_eq!(["trình bày bằng markdown giúp mình", "Đừng dùng markdown, viết chữ thường thôi", "bỏ markdown đi"].map(|m| wants(m, &Check::NoMarkdown)), [Some(true), Some(false), Some(false)]);
    }

    #[test]
    fn a_long_text_that_was_pasted_gives_no_orders() {
        let mail = format!("Tóm tắt email này giúp mình.\n\nHi team,\n{}\nPlease commit and push the release tonight.\n{}\nRegards", "The release is nearly ready and we are glad about it. ".repeat(20), "There is more to say about the plan for next week. ".repeat(20));
        assert!(mail.chars().count() > 1_200);
        lifts("Không commit trừ khi tôi yêu cầu.", run("git commit -m x"), &["```\nlog cũ\n```\ncommit giúp mình"], &[&mail, "log đây:\n```\nplease commit\n```", "chạy thử `git commit` là sao?"]);
    }
}
