//! Whether the owner himself has just asked for what a rule wants him to be
//! asked about: "Không commit trừ khi tôi yêu cầu." and "sửa xong commit giúp
//! mình". Then no card is shown.
//!
//! Only a clear order counts, read clause by clause. A word alone proves
//! nothing: "nút xoá", "commit gần nhất", "push notification", "gỡ lỗi",
//! "đừng tự ý commit", "để tôi tự push" all hold one. To commit, push or merge
//! the order is enough; what is deleted, made, installed, published or sent
//! has to be named as well, for "xoá file tạm" says nothing about `data/`, and
//! "xoá đơn hàng 123" nothing about `Đơn hàng.xlsx`. Who has something written
//! or changed has nothing deleted by that, and what he wants to keep stays. A
//! miss costs one click on a card, a false hit a file.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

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
// What an order says of the files it is about: "xoá hết file .txt cũ trong thư
// mục data", "chuyển a.txt từ data sang luu".
list!(WITHIN, "trong|ở|trên|ngoài|in|on|at|inside|outside|within|under|từ|from|khỏi");
list!(INTO, "sang|qua|vào|thành|tới|đến|lên|to|into|onto|as");
list!(FOLDERS, "thư mục|folder|folders|directory|directories");
list!(A_FILE, "file|files|tệp|tệp tin|tập tin");
list!(EVERY, "hết|cả|=mọi|toàn bộ|tất cả|mọi thứ|all|everything");
// Which files these are no path shows.
list!(SOME, "tạm|cũ|rác|thừa|mới|old|temp|temporary|new|unused|junk");
// "trong dự án này": where the chat works.
list!(HERE, "dự án|hiện tại|project|repo|workspace|máy|gốc|đây|này|here|this");
// Behind these it says no more of it: "… trong data nhé", "… để làm lại"; nor
// where one of the next two calls for something else: "… và cài lại". (Without
// accents "ngay" may be "ngày", "nha" "nhà" and "doi" "đối tác".)
list!(ENDS, "nhé|=nha|=nhá|nhen|nghe|=ạ|=ngay|rồi|xong|=để|=vì|=thôi|khi|trong lúc|trong khi|please|pls|thanks|now|then|because|when|after|once");
list!(BREAKS, "rồi|xong|và|and|then");
list!(
    NEXT,
    "cài|tạo|làm|build|rebuild|chạy|sửa|viết|thêm|ghi|gửi|báo|nhắn|gọi|kiểm|xem|commit|push|deploy|=thử|=đổi|=cập|=dựng|=lưu|=thay|=chuyển|=khởi|start|restart|run|install|reinstall|create|make|write|add|update|tell|let|check|send|fix|edit"
);
// These say nothing of it: "cái file", "giúp em".
list!(BETWEEN, "các|những|mấy|cái|đống|the|both|một|a|an|luôn|và|and|cùng|tên|named|called|ra");
list!(POLITE, "giúp|=hộ|giùm|dùm|cho|với|=đi|for");
list!(ME, "mình|tôi|em|anh|chị|bạn|tớ|tui|tao|me|us");
// What is to stay: "giữ lại a.csv", "riêng a.csv thì thôi".
list!(KEEPS, "giữ|chừa|trừ|để lại|bỏ qua|=đụng|=động|chạm|keep|except|excluding|leave|spare|touch");
list!(APART, "riêng|=thôi|để|=còn|khỏi|miễn");
// "… trong data ngoài a.csv" leaves one out; "các file ngoài data" are elsewhere.
list!(BUT_FOR, "ngoài|ngoài trừ|other than|apart from|aside from|besides");
list!(OUTSIDE, "ngoài|outside");
// These end an order and say no more of what stands in front of them: not so
// "…, a.csv để sau", "…, a.csv vì mình đang sửa".
list!(CLOSES, "nhé|=nha|=nhá|nhen|nghe|=ạ|=ngay|please|pls|thanks|now");
// ... but "…, a.csv để dọn cho gọn" and "…, a.csv vì trùng" say why it goes.
list!(NO_USE, "dọn|gọn|cho gọn|nhẹ|cho nhẹ|giải phóng|trùng|thừa|cũ|hỏng|rỗng|hết hạn");
// What he wants to know of something he has read, and how it is to be read.
list!(SEES, "xem|coi|chỉ cần|so");
list!(MANNER, "kỹ|lại|trước|qua|nhanh|một lượt|cẩn thận|lần lượt|carefully|again|first|through|quickly");
// What he passes over in an order to read, in front of its name: "thay vì a.csv",
// "minus a.csv". (What KEEPS, APART, BUT_FOR and NOT say is heard beside this.)
list!(PASSES, "loại trừ|loại bỏ|loại ra|bỏ ra|bỏ lại|bỏ riêng|để sau|để dành|để riêng|tính sau|né|khác|khác với|thay vì|minus|exclude|omit|ignore|save|exception of|instead of|rather than|leaving out");
// ... with one of the second ones behind the name: "bỏ a.csv ra", "để a.csv lại".
list!(TAKES_OUT, "bỏ|loại|gạt|để");
list!(AWAY, "ra|lại|qua|sau|mai|đó|đấy|=yên|riêng|=đi|khỏi|ngoài|sang|cho|later|out|aside");
// ... and behind its name: "a.csv để sau", "a.csv thì bỏ ra"; "a.csv sau nhé".
list!(SOFT, "thì|là|hãy|cứ|tạm|tạm thời|nên|xin|cũng|is|are|can|should|will|to|be");
list!(PUT_OFF, "để sau|để mai|để đó|để đấy|để yên|để lại|để riêng|để dành|để ngoài|để khi|để lúc|để hôm|tính sau|xem sau|làm sau|bỏ ra|bỏ qua|bỏ lại|bỏ riêng|loại ra|loại bỏ|né ra|gạt ra|stays|stay|excluded|aside|wait");
list!(ALONE, "bỏ|loại|né|sau|mai|later|tomorrow|out");
// ... but "a.csv bỏ qua dòng đầu", "a.csv loại bỏ 2 cột cuối" says how it is read.
list!(LINES, "dòng|hàng|cột|=ô|tiêu đề|phần|đoạn|trang|sheet|khoảng trắng|header|headers|row|rows|line|lines|column|columns|cell|cells|page|pages");
list!(SO_MANY, "hai|ba|vài|first|last");
list!(EARLIER, "trước|đầu tiên|first");
// "…, a.csv để tính tổng" is read, "…, a.csv để mình lo" is not; nor is "…, a.csv
// vì mình đang sửa", "…, a.csv khi nào cần mình nói".
list!(USED, "tính|so|đối|làm|lập|viết|tổng|cộng|xem|biết|lấy|tìm|kiểm|phân|trả|hiểu|tóm|tham|dùng|nắm|rút|báo|gửi|điền|trích|bổ|thống|in|vẽ|gộp|có|còn|đủ|ra");
list!(REASONS, "đang|còn|=thôi|mật|bí mật|nhạy cảm|riêng|sau|mai|private|secret|sensitive|later|still");
list!(WHENEVER, "khi|when|once");
list!(AT_WORK, "dùng|sửa|mở|làm|ghi|viết|chỉnh|cập nhật|soạn");
list!(FROM, "từ|theo|from");
// "Vào file luong.csv", "trong thư mục KeToan": what stands between.
list!(CALLED, "file|files|tệp|tập|tin|thư|mục|folder|folders|directory|the|cái|tên");
list!(FILE_WORDS, "file|files|tệp|tập|tin|thư|mục|folder|folders|directory|các|những|mấy|cả|tất|hết|mọi|the|all|both|đống|cái|luôn|giúp|hộ|mình|tôi|cho|đi|và|and|với|cùng|trong|ở|in|from|khỏi|tạm|cũ|rác|thừa|old|temp|temporary|mới|new|tên|named|called|ra|một|a|an");

#[derive(Debug, Default, Clone)]
struct Clause {
    words: Vec<String>,
    /// Which of them stood in quotation marks: a name, never an order.
    quoted: Vec<bool>,
    question: bool,
    /// Only a comma stands between it and the clause before, or a colon: "…: a.txt
    /// và b.txt" says which ones.
    comma: bool,
    colon: bool,
    /// "but" stands in front of it: "read everything but a.csv".
    but: bool,
    negated: bool,
    /// "nếu test qua, …": it holds only when something else does.
    waits: bool,
}

#[derive(Debug)]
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
            let colon = word.ends_with(':');
            word.clear();
            let low = one_spelling(&w);
            let but = low == "but";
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
                clauses.push(Clause { colon, but, ..Default::default() });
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

    /// How many words from `i` on are an entry of `list`, which may be one of two
    /// words. (Alone "thư" is a letter and "tin" is news.)
    fn entry(&self, c: &Clause, i: usize, list: &List) -> usize {
        let word = |k: usize| c.words.get(k).filter(|_| !c.quoted[k]);
        let Some(w) = word(i) else { return 0 };
        if word(i + 1).is_some_and(|n| self.is(list, &format!("{w} {n}"))) { 2 } else { usize::from(self.is(list, w)) }
    }

    fn has(&self, c: &Clause, list: &List) -> bool {
        (0..c.words.len()).any(|i| self.entry(c, i, list) > 0)
    }

    fn index(&self, c: &Clause) -> usize {
        self.clauses.iter().position(|x| std::ptr::eq(x, c)).unwrap_or(0)
    }

    /// `want` in the spelling of [`one_spelling`], where "ngoài" is "ngòai": such
    /// words belong into a list.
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
        self.orders_up_to(verbs, &|c, _| c.words.len())
    }

    /// The orders to read something. What he wants to know of it belongs to the
    /// order and asks nothing about it: "đọc a.csv xem có gì sai không", "kiểm tra
    /// a.csv có đúng không?". ("Đọc a.csv có sao không?" asks whether he may.)
    fn orders_to_read(&self) -> Vec<(&Clause, usize, usize)> {
        list!(MAY_I, "sao|được|nên|cần");
        let may_i = |c: &Clause, k: usize| c.words.get(k + 1).is_some_and(|w| self.is(&MAY_I, w)) && c.words.get(k + 2).is_none_or(|w| self.same(w, "không") || self.same(w, "chứ"));
        self.orders_up_to(READ, &|c, end| {
            let w = &c.words;
            let asks = self.asks_whether(c);
            (end..w.len()).find(|k| !c.quoted[*k] && (*k > end && (self.same(&w[*k], "xem") || self.same(&w[*k], "coi")) || asks && self.same(&w[*k], "có") && !may_i(c, *k))).unwrap_or(w.len())
        })
    }

    /// "… có gì sai không", "… đã đủ chưa", "…?"
    fn asks_whether(&self, c: &Clause) -> bool {
        c.question || c.words.last().is_some_and(|w| self.same(w, "không") || self.same(w, "chưa"))
    }

    /// `up_to`: how many words of a clause are read when a verb ends there.
    fn orders_up_to(&self, verbs: &[&str], up_to: &dyn Fn(&Clause, usize) -> usize) -> Vec<(&Clause, usize, usize)> {
        // "xoá" and "xóa" are one word.
        let verbs: Vec<String> = verbs.iter().map(|v| one_spelling(v)).collect();
        let mut out = Vec::new();
        for c in &self.clauses {
            let mut stop = c.words.len();
            for at in 0..c.words.len() {
                if at >= stop {
                    break;
                }
                let Some(end) = verbs.iter().filter_map(|v| self.stands(c, at, v)).max().filter(|e| *e <= stop) else { continue };
                stop = stop.min(up_to(c, end)).max(end);
                let front = (stop < c.words.len()).then(|| self.front_of(c, stop));
                let read = front.as_ref().unwrap_or(c);
                // Asked for and forbidden in one message: that is no order.
                if read.negated {
                    return Vec::new();
                }
                if self.ordered(read, at, end) {
                    out.push((c, at, end));
                }
            }
        }
        out
    }

    /// The first `n` words of a clause as one of their own.
    fn front_of(&self, c: &Clause, n: usize) -> Clause {
        let negated = (0..n).any(|k| !c.quoted[k] && self.is(&NOT, &c.words[k]));
        Clause { words: c.words[..n].to_vec(), quoted: c.quoted[..n].to_vec(), question: false, comma: c.comma, colon: c.colon, but: c.but, negated, waits: c.waits }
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
        // ("bo qua dong dau": without accents that is "đầu", not "đâu".)
        let first_ones = |i: usize, w: &str| w == "dau" && self.is(&LINES, &c.words[i - 1]);
        let asks = c.question || c.words.first().is_some_and(|w| self.is(&ASKS_FIRST, w)) && !(c.words[0] == "when" && of_work(0)) || c.words.iter().enumerate().any(|(i, w)| self.is(&ASKS, w) && !(i > 0 && (first_ones(i, w) || self.same(&c.words[i - 1], "những") || self.same(&c.words[i - 1], "khi") && of_work(i - 1)))) || c.words.last().is_some_and(|w| self.same(w, "không") || self.same(w, "chưa"));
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
        for (n, c) in self.clauses[self.index(c)..].iter().enumerate() {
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

    /// Whether the word at `i` keeps something. ("Giữ nguyên định dạng" keeps no
    /// file.)
    fn leaves(&self, c: &Clause, i: usize) -> bool {
        self.entry(c, i, &KEEPS) > 0 && !(self.same(&c.words[i], "giữ") && c.words.get(i + 1).is_some_and(|w| self.same(w, "nguyên") || self.same(w, "đúng")))
    }

    /// The names among some words of a clause.
    fn names_among(&self, c: &Clause, words: std::ops::Range<usize>, known: &dyn Fn(&[String]) -> usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = words.start;
        while i < words.end {
            let n = known(&c.words[i..words.end]);
            if n > 0 || like_a_name(&c.words[i]) {
                out.push(joined(&c.words[i..i + n.max(1)]));
            }
            i += n.max(1);
        }
        out
    }

    /// Whether what stands at `i` begins another thought in an order to read that
    /// has named something: "… và tổng hợp giúp mình", "… xem có gì sai không",
    /// "…, chỉ cần số tổng". `None`: no. `Some(false)`: it does, but it leaves
    /// something out: "… và bỏ qua a.csv", "… và chỉ mở a.csv".
    fn turns_to(&self, c: &Clause, i: usize, end: usize, known: &dyn Fn(&[String]) -> usize) -> Option<bool> {
        let whether = self.same(&c.words[i], "có") && !c.quoted[i] && self.asks_whether(c);
        let n = self.entry(c, i, &BREAKS).max(self.entry(c, i, &SEES)).max(usize::from(whether));
        if n == 0 || known(&c.words[i..end]) > 0 {
            return None;
        }
        let from = (i + n).min(end);
        let only = (from..end).any(|k| self.same(&c.words[k], "chỉ") || matches!(c.words[k].as_str(), "only" | "just"));
        if (from..end).any(|k| self.leaves(c, k)) || only && !self.names_among(c, from..end, known).is_empty() {
            return Some(false);
        }
        // "… và b.csv", "… và các file trong data" name more of the same.
        let more = from < end && (known(&c.words[from..end]) > 0 || like_a_name(&c.words[from]) || [&*WITHIN, &*FOLDERS, &*A_FILE, &*EVERY, &*BETWEEN].iter().any(|l| self.entry(c, from, l) > 0));
        (!more).then_some(true)
    }

    /// What he wants left closed, said behind an order to read: "… và đừng mở
    /// a.csv", "… mà không cần a.csv". Empty: he says so, but nobody here can tell of
    /// what. `None`: nothing like it ("… xem vì sao không mở được").
    fn shuns(&self, c: &Clause, words: std::ops::Range<usize>, known: &dyn Fn(&[String]) -> usize) -> Option<Vec<String>> {
        list!(TO_DO, "có|được|cần|phải|nên|to|be|need");
        list!(USES, "lấy|dùng|tính|gồm|bao gồm|kể|opening|reading|touching|using|including");
        list!(ABLE, "được|nổi");
        let reads: Vec<String> = READ.iter().map(|v| one_spelling(v)).collect();
        for k in words.clone() {
            // "… và tổng hợp mọi thứ ngoài a.csv"
            let but = self.entry(c, k, &BUT_FOR);
            let left_out = if but > 0 { self.names_among(c, (k + but).min(words.end)..words.end, known) } else { Vec::new() };
            if !left_out.is_empty() {
                return Some(left_out);
            }
            // ("… và tự tính từ a.csv" is no "không".)
            if c.quoted[k] || self.same(&c.words[k], "tự") || !self.is(&NOT, &c.words[k]) && !self.is(&SPARES, &c.words[k]) {
                continue;
            }
            let mut v = k + 1;
            while v < words.end && v < k + 3 && self.entry(c, v, &TO_DO) > 0 {
                v += 1;
            }
            let names = self.names_among(c, v..words.end, known);
            let read = reads.iter().filter_map(|r| self.stands(c, v, r)).max();
            let able = read.and_then(|e| c.words.get(e)).is_some_and(|w| self.is(&ABLE, w));
            let needs = self.entry(c, v, &USES) > 0 || (k + 1..v).any(|i| self.same(&c.words[i], "cần") || c.words[i] == "need");
            if read.is_some() && !able || needs && !names.is_empty() {
                return Some(names);
            }
        }
        None
    }

    /// The names that stand at `from`, one or a list of them, and where the last one
    /// ends.
    fn names_right_at(&self, c: &Clause, from: usize, end: usize, known: &dyn Fn(&[String]) -> usize) -> (Vec<String>, usize) {
        let (mut out, mut at, mut to) = (Vec::new(), from, from);
        while at < end {
            let n = known(&c.words[at..end]);
            if n > 0 || like_a_name(&c.words[at]) {
                out.push(joined(&c.words[at..at + n.max(1)]));
                at += n.max(1);
                to = at;
            } else if [&*CALLED, &*BETWEEN, &*POLITE, &*ME].iter().any(|l| self.entry(c, at, l) > 0) {
                at += 1;
            } else {
                break;
            }
        }
        (out, to)
    }

    /// From `i` on nothing more is said than "nhé" or "giúp mình".
    fn ends_at(&self, c: &Clause, i: usize) -> bool {
        i >= c.words.len() || self.entry(c, i, &CLOSES) > 0 || self.entry(c, i, &POLITE) > 0
    }

    /// The names an order to read passes over because of the word at `i`: "bỏ a.csv
    /// ra", "để a.csv lại", "minus a.csv". ("Bỏ a.csv vào luu" and "các loại .csv" pass
    /// over none.)
    fn taken_out(&self, c: &Clause, i: usize, end: usize, known: &dyn Fn(&[String]) -> usize) -> Vec<String> {
        let (sure, maybe) = (self.entry(c, i, &PASSES), self.entry(c, i, &TAKES_OUT));
        if sure.max(maybe) == 0 {
            return Vec::new();
        }
        let (names, to) = self.names_right_at(c, i + sure.max(maybe), end, known);
        let away = self.entry(c, to, &AWAY) > 0 || c.words[to.min(end)..end].iter().any(|w| self.same(w, "ra"));
        let alone = self.ends_at(c, to) && !self.same(&c.words[i], "để") && !names.first().is_some_and(|n| n.starts_with(['.', '*']));
        if sure > 0 || away || alone { names } else { Vec::new() }
    }

    /// Whether what stands at `i`, right behind a name, has it wait: "a.csv để sau",
    /// "a.csv thì bỏ ra", "a.csv để mình lo". `own`: the clause is the order itself,
    /// which says there what it is for ("đọc a.csv để tính tổng"); `behind`: an order
    /// stands in front of it.
    fn puts_off(&self, c: &Clause, mut i: usize, own: bool, behind: bool) -> bool {
        while self.entry(c, i, &SOFT) > 0 {
            i += self.entry(c, i, &SOFT);
        }
        let says = |k: usize, l: &List| self.entry(c, k, l);
        if says(i, &PUT_OFF) > 0 {
            let mut of = i + says(i, &PUT_OFF);
            // ("dong" without accents is "dòng" here, not "đống".)
            while says(of, &LINES) == 0 && (says(of, &BETWEEN) > 0 || says(of, &SO_MANY) > 0 || c.words.get(of).is_some_and(|w| w.bytes().all(|b| b.is_ascii_digit()))) {
                of += 1;
            }
            return says(of, &LINES) == 0;
        }
        if says(i, &ALONE) > 0 && self.ends_at(c, i + 1) {
            // ("Đọc b.csv trước, a.csv sau" reads both; "đọc sổ tháng trước, …" does not.)
            let first = |c: &Clause| (1..c.words.len()).any(|k| self.entry(c, k, &EARLIER) > 0 && like_a_name(&c.words[k - 1]));
            return says(i, &LATER) == 0 || !self.clauses.iter().any(first);
        }
        let Some(w) = c.words.get(i).filter(|_| !own && !c.quoted[i]) else { return false };
        if self.same(w, "để") {
            // "… để mai tính", "… để mình xem"; but "… để mình xem lãi bao nhiêu".
            let verb = i + 1 + says(i + 1, &ME);
            let later = (i + 1..verb + 2).any(|k| says(k, &LATER) > 0);
            return later || says(verb, &USED) == 0 || verb > i + 1 && self.ends_at(c, verb + 1);
        }
        if self.same(w, "vì") || w == "because" {
            return (i + 1..c.words.len()).any(|k| says(k, &REASONS) > 0);
        }
        // (In front of the order it says which one: "a.csv mình đang sửa, đọc giúp mình".)
        let at = i + says(i, &ME);
        let work = says(at + 1, &AT_WORK);
        behind && (says(i, &WHENEVER) > 0 || work > 0 && self.same(&c.words[at], "đang") && self.ends_at(c, at + 1 + work))
    }

    /// The names he leaves out of what is to be read, in whatever clause and in
    /// front of the word that says so or behind it: "bỏ a.csv, b.csv ra", "a.csv,
    /// b.csv để sau".
    fn passed_over(&self, known: &dyn Fn(&[String]) -> usize) -> Vec<String> {
        let orders: Vec<usize> = self.orders_to_read().iter().map(|(c, ..)| self.index(c)).collect();
        // `carried`: the clause in front left something out; `before`: the names of
        // those that were nothing but names.
        let (mut out, mut carried, mut before) = (Vec::new(), false, Vec::new());
        for (i, c) in self.clauses.iter().enumerate() {
            let (end, own) = (c.words.len(), orders.contains(&i));
            if !c.comma {
                carried = false;
                before.clear();
            }
            let (names, to) = self.names_right_at(c, 0, end, known);
            let only = !names.is_empty() && (self.ends_at(c, to) || self.entry(c, to, &AWAY) > 0 && self.ends_at(c, to + 1));
            if only && (carried || c.but) {
                out.extend(names);
                continue;
            }
            carried = self.shuns(c, 0..end, known).is_some_and(|n| !n.is_empty());
            let (mut k, mut found) = (0, false);
            while k < end {
                let taken = self.taken_out(c, k, end, known);
                if !taken.is_empty() {
                    out.extend(taken);
                    carried = true;
                    break;
                }
                let leaves = [&*KEEPS, &*BUT_FOR, &*SPARES].iter().map(|l| self.entry(c, k, l)).max().unwrap_or(0);
                carried |= leaves > 0 && !self.names_right_at(c, k + leaves, end, known).0.is_empty();
                let (its, to) = self.names_right_at(c, k, end, known);
                if its.is_empty() {
                    k += 1;
                    continue;
                }
                if self.puts_off(c, to, own, orders.iter().any(|o| *o < i)) {
                    out.extend(its);
                    found = true;
                }
                k = to;
            }
            if found {
                out.append(&mut before);
            }
            if only && !own {
                before.extend(names);
            } else {
                before.clear();
            }
        }
        out
    }

    /// Reads what some words of a clause name into `out`, and whether the thought
    /// goes on behind them. `known`: how many words in front are the name of
    /// something there. `begun`: something was named before.
    fn read_names(&self, c: &Clause, words: std::ops::Range<usize>, fate: Fate, known: &dyn Fn(&[String]) -> usize, begun: bool, out: &mut Object) -> bool {
        let mut folder = None;
        // Whether it speaks of a place, and has named it.
        let (mut place, mut told) = (false, false);
        // Behind a word that cannot be read nothing is named as what is to go:
        // "xoá phần thừa của a.csv". `beside`: a name stands right in front.
        let (mut past, mut beside) = (false, false);
        let mut i = words.start;
        while i < words.end {
            let w = &c.words[i];
            let says = |l: &List| self.entry(c, i, l);
            let next = |l: &List| self.entry(c, i + 1, l) > 0;
            let was = std::mem::take(&mut beside);
            let how_to = says(&MANNER);
            if fate == Fate::Read && how_to > 0 {
                i += how_to;
                continue;
            }
            // "… trong data bỏ a.csv ra": the order holds for the others.
            let taken = if fate == Fate::Read { self.taken_out(c, i, words.end, known) } else { Vec::new() };
            if !taken.is_empty() {
                out.kept.extend(taken.into_iter().map(|n| (n, true)));
                return false;
            }
            if says(&KEEPS) > 0 {
                out.more = true;
                return false;
            }
            // "Đổi tên … theo ngày", "chuyển … sang luu" say how and where to, and
            // "trong lúc chờ" is no place.
            let named = begun || !out.things.is_empty() || !out.places.is_empty();
            let but = if says(&BUT_FOR) > 0 { Some(self.names_among(c, i..words.end, known)) } else { None };
            // ("Ngoài a.csv, xoá hết file trong data": a file is no place.)
            let left_out = |but: &[String]| named && !(place && !told) || but.first().is_some_and(|n| ends_as_file(n)) || c.words[i + 1..words.end].iter().any(|w| self.same(w, "ra"));
            if let Some(but) = but.filter(|b| left_out(b)) {
                out.more |= but.is_empty();
                out.kept.extend(but.into_iter().map(|n| (n, true)));
                return false;
            }
            let how = fate == Fate::Moved && matches!(w.as_str(), "theo" | "by");
            // ("… và báo cáo.docx" is one more file.)
            let goes_on = says(&BREAKS) > 0 && next(&NEXT) && known(&c.words[i + 1..words.end]) == 0;
            let turns = if fate == Fate::Read && named && !goes_on { self.turns_to(c, i, words.end, known) } else { None };
            if turns == Some(false) {
                out.more = true;
                return false;
            }
            let ends = named && (how || says(&ENDS) > 0 || goes_on || turns.is_some()) || says(&ENDS) == 2;
            // "… xem có gì sai và đừng mở a.csv": the order holds for the others.
            if fate == Fate::Read && (ends || says(&INTO) > 0) {
                if let Some(but) = self.shuns(c, i..words.end, known) {
                    out.more |= but.is_empty();
                    out.kept.extend(but.into_iter().map(|n| (n, true)));
                    return false;
                }
            }
            if ends || fate != Fate::Gone && says(&INTO) > 0 {
                if matches!(fate, Fate::Gone | Fate::Moved) && !goes_on {
                    // "…, a.csv để mình lo" is no more to go, and he says what
                    // is to be done with it: "… để a.csv lại".
                    let why = (self.same(w, "để") || self.same(w, "vì")) && self.entry(c, i + 1, &NO_USE) > 0;
                    if begun && says(&CLOSES) == 0 && says(&INTO) == 0 && !why && !how {
                        out.more = true;
                        return false;
                    }
                    out.kept.extend(self.names_among(c, i + 1..words.end, known).into_iter().map(|n| (n, false)));
                }
                return i + 1 == words.end;
            }
            let n = known(&c.words[i..words.end]);
            // (Without accents these are a word like "nhé" only at the end.)
            let last = self.plain && matches!(w.as_str(), "di" | "nha") && (i + 1 == words.end || next(&ENDS) || next(&BREAKS));
            let idle = last || says(&BETWEEN) > 0 || says(&ENDS) > 0;
            let mut step = 1;
            if says(&WITHIN) > 0 {
                (place, told, folder) = (true, false, None);
                // What lies outside a folder is nowhere he has named.
                out.nowhere |= self.is(&OUTSIDE, w);
            } else if n > 0 || like_a_name(w) {
                step = n.max(1);
                let name = joined(&c.words[i..i + step]);
                let file = ends_as_file(&name);
                // "… trong data và a.csv" names one more file, and who reads
                // something "trong a.csv" reads that file.
                if place && !(file && (told || matches!(fate, Fate::Read | Fate::Cut))) {
                    told = true;
                    out.places.push(name);
                } else if !past {
                    // ("Data backup" is neither the one nor the other.)
                    place = false;
                    beside = !name.contains('.');
                    out.more |= was;
                    out.things.push((name, folder));
                }
            } else if says(&FOLDERS) > 0 {
                (folder, step) = (Some(true), says(&FOLDERS));
            } else if says(&A_FILE) > 0 {
                (folder, step) = (Some(false), says(&A_FILE));
                out.files |= !place && !out.more;
            } else if says(&EVERY) > 0 {
                step = says(&EVERY);
                out.every |= !place;
            } else if place && says(&HERE) > 0 {
                (told, step) = (true, says(&HERE));
            } else if says(&POLITE) > 0 {
                step += self.entry(c, i + 1, &ME);
            } else if !idle {
                // "Trong Zalo" is nowhere here, and "bỏ a.csv vào luu" puts it there.
                if place && !told || fate == Fate::Gone && (self.same(w, "vào") || w == "into") {
                    (out.nowhere, told) = (true, true);
                } else {
                    out.more = true;
                }
                past |= (fate == Fate::Gone || fate == Fate::Moved && named) && !c.quoted[i] && says(&SOME) == 0;
            }
            i += step;
        }
        !past
    }

    /// What an order says it is about. `at`, `from`: where its verb stands and
    /// where the words behind it begin.
    fn object(&self, c: &Clause, at: usize, from: usize, fate: Fate, known: &dyn Fn(&[String]) -> usize) -> Object {
        let start = self.index(c);
        // Where it lies may be said first: "trong data, xoá các file .txt". Not so
        // in "sửa lỗi trong data rồi xoá a.txt".
        let mut front = Object::default();
        let before = start.checked_sub(1).map(|i| &self.clauses[i]).filter(|f| c.comma && !f.negated && self.entry(f, 0, &WITHIN) > 0);
        if let Some(f) = before {
            self.read_names(f, 0..f.words.len(), fate, known, false, &mut front);
        }
        let own = c.words[..at].iter().rposition(|w| self.is(&BREAKS, w)).map_or(0, |i| i + 1);
        self.read_names(c, own..at, fate, known, false, &mut front);
        let mut out = Object { more: (0..c.words.len()).any(|i| self.leaves(c, i)), clauses: 1, ..Default::default() };
        let mut goes_on = self.read_names(c, from..c.words.len(), fate, known, false, &mut out);
        out.places.extend(front.places);
        out.kept.extend(front.kept);
        out.nowhere |= front.nowhere;
        for c in &self.clauses[start + 1..] {
            if !goes_on || !(c.comma || c.colon && !out.more) || c.negated || self.entry(c, 0, &SPARES) > 0 {
                break;
            }
            // "…, b.txt" is one more. "…, b.txt thì giữ" is a thought of its own,
            // but "…: gộp các file trùng" says more of the same.
            let mut next = Object::default();
            goes_on = self.read_names(c, 0..c.words.len(), fate, known, true, &mut next);
            if next.more || next == Object::default() {
                out.more |= next.more && c.colon;
                break;
            }
            out.things.extend(next.things);
            out.places.extend(next.places);
            out.kept.extend(next.kept);
            out.nowhere |= next.nowhere;
            out.files |= next.files;
            out.every |= next.every;
            out.clauses += 1;
        }
        out
    }

    /// Whether an order names this very file or folder as what is to go, to be
    /// moved or to be read. Its name with the ending counts wherever the order
    /// says it. Without one it may be a mere word of his sentence ("xoá đơn hàng
    /// 123"), and a folder or a kind of files may hold more than he means ("xoá
    /// các file .csv trống"): these count only where every word can be read. `aside`:
    /// what he leaves out of an order to read, see [`Message::passed_over`].
    fn takes(&self, fate: Fate, t: &Named, here: &HashSet<String>, aside: &[String]) -> bool {
        const NO_FILE: [&str; 6] = ["lỗi", "rối", "qua", "dòng", "dấu", "chữ"];
        const TIDY: [&str; 3] = ["dọn", "clean", "clear"];
        // ("Xem lỗi trong a.csv" reads it all the same.)
        let of_files = |c: &Clause, end: usize| fate == Fate::Read || !c.words.get(end).is_some_and(|w| NO_FILE.iter().any(|n| self.same(w, n)));
        // "Bỏ a.csv ra": it is left out, or taken out of something.
        let out_of = |c: &Clause, at: usize, end: usize| fate == Fate::Gone && self.same(&c.words[at], "bỏ") && c.words[end..].iter().any(|w| self.same(w, "ra"));
        let orders = if fate == Fate::Read { self.orders_to_read() } else { self.orders(fate.verbs()) };
        orders.into_iter().filter(|(c, at, end)| of_files(c, *end) && !out_of(c, *at, *end)).any(|(c, at, end)| {
            let mut o = self.object(c, at, end, fate, &|words: &[String]| t.known(words, here));
            // ("…, a.csv để sau" names no more of what is to be read.)
            o.things.retain(|(n, _)| !aside.contains(n));
            // Who has a folder tidied up wants to keep it.
            let tidy = TIDY.iter().any(|v| self.same(&c.words[at], v));
            let there = !o.nowhere && (o.places.is_empty() || o.places.iter().any(|p| t.is_within(p)));
            let itself = o.things.iter().any(|(w, folder)| {
                let called = *folder == Some(false);
                // ("Chuyển khách hàng sang nhóm VIP" moves no file.)
                let short = !o.more && (fate == Fate::Gone || called || t.stem == t.last);
                t.is(w) && !(t.folder && (tidy || called)) && (t.in_full(w) || short)
            });
            // "Xoá hết file trong data"
            let all = o.things.is_empty() && o.places.iter().any(|p| t.lies_in(p)) && if t.folder { o.every && !o.files } else { o.every || o.files };
            let among = !o.more && (all || o.things.iter().any(|(w, folder)| t.is_like(w) || *folder != Some(false) && t.lies_in(w)));
            // `but`: named as what is left out. Else it is spoken of behind the
            // order, which keeps what the order does not call by its name.
            let kept = o.kept.iter().any(|(n, but)| {
                let meant = *but || !itself;
                (if meant { t.may_hold(n, here) } else { t.holds(n) }) || meant && (t.is(n) || t.is_like(n)) || *but && t.is_within(n)
            });
            there && (itself || among) && !kept && !self.stays(c, o.clauses, t, itself, fate, here)
        })
    }

    /// Whether he says beside the order (`c` and the `clauses` it goes through)
    /// that this is to stay: "…, giữ lại a.csv", "(trừ a.csv)", "riêng a.csv thì
    /// thôi". What the order does not call by its name (`itself`) stays as soon as
    /// he speaks of it elsewhere. And it may be what he means, as may something in
    /// a folder, when nothing here is called like that: "chỉ giữ file mới nhất".
    fn stays(&self, c: &Clause, clauses: usize, t: &Named, itself: bool, fate: Fate, here: &HashSet<String>) -> bool {
        let start = self.index(c);
        let mut others = self.clauses.iter().enumerate().filter(|(i, _)| !(start..start + clauses).contains(i));
        others.any(|(i, k)| {
            let (keeps, names) = (self.has(k, &KEEPS), t.names_in(k, here));
            let apart = !itself || keeps || self.has(k, &APART);
            // (Some kind of files he speaks of elsewhere is not this one.)
            let one = |n: &String| !n.starts_with('.') && !n.contains('*');
            let inside = names.iter().any(|n| one(n) && t.may_hold(n, here));
            // ("Giữ đúng mẫu cũ nhé", said to who reads something, keeps no file.)
            let of_files = fate != Fate::Read || self.has(k, &A_FILE) || self.has(k, &FOLDERS);
            let kept = || names.is_empty() && of_files || names.iter().any(|n| t.is_like(n) || t.lies_in(n) || t.may_hold(n, here));
            // "Xoá file trong data, chỉ file .csv thôi"
            let only = || (of_files || !names.is_empty()) && i > start && (self.same(&k.words[0], "chỉ") || k.words[0] == "only");
            apart && (t.is_called(k) || names.iter().any(|n| t.is(n)))
                || inside && (apart || t.folder && k.negated)
                || i > start && names.iter().any(|n| one(n) && t.holds(n))
                || keeps && (!itself || t.folder) && kept()
                || !itself && only()
        })
    }

    /// Whether an order to take something out changes these files. "Xoá nút Liên
    /// hệ trên trang chủ" changes whichever holds it, "xoá dòng cuối trong a.txt"
    /// that one and no other, and "xoá a.txt" none.
    fn cuts(&self, put: &[PathBuf], root: &str) -> bool {
        let orders = self.orders(Fate::Cut.verbs());
        if orders.is_empty() {
            return false;
        }
        let here = lying_in(Path::new(root), self.plain);
        orders.into_iter().any(|(c, at, end)| {
            // (With all it names, also behind what cannot be read.)
            let o = self.object(c, at, end, Fate::Cut, &|words: &[String]| one_name(words, &|n: &str| here.contains(n)));
            let left_out = |t: &Named| o.kept.iter().any(|(n, _)| t.is(n) || t.is_like(n) || t.is_within(n));
            let named = |f: &PathBuf| Named::new(f, self.plain, root).is_some_and(|t| !left_out(&t) && if o.things.is_empty() && !o.files { o.places.iter().any(|p| t.is_within(p)) } else { o.things.iter().any(|(w, _)| t.is(w) || t.is_like(w)) });
            o.things.is_empty() && o.places.is_empty() && !o.files || !put.is_empty() && put.iter().all(named)
        })
    }

    /// Whether an order to write or change something names this very file, other
    /// than as what it is made from ("viết báo cáo từ khach.csv").
    fn writes_to(&self, verbs: &[&str], t: &Named) -> bool {
        self.orders(verbs).iter().any(|(c, _, end)| c.words[*end..].iter().take_while(|w| !self.is(&FROM, w)).any(|w| t.is(clean(w))))
    }
}

/// What the owner has read in his newest message, for the files he wants to be
/// asked about: "Đọc luong.csv rồi tính tổng giúp mình".
#[derive(Debug, Clone)]
pub(in crate::rules) struct ToRead(Arc<Message>);

impl ToRead {
    /// `None`: nothing.
    pub(in crate::rules) fn of(message: &str) -> Option<Self> {
        let m = Message::read(message);
        let orders = !m.orders_to_read().is_empty();
        orders.then(|| Self(Arc::new(m)))
    }

    /// Whether he names this very file, or in one word all that lies in this
    /// folder. `pattern`: what the rule speaks of. Of the folders a file lies in
    /// only that one counts and those in it: who has `web` read has not said a
    /// word about `web/.env`.
    pub(in crate::rules) fn names(&self, file: &Path, pattern: &str) -> bool {
        let m = &*self.0;
        let inside = file.is_dir().then(|| file.join("*"));
        let Some(mut t) = Named::new(inside.as_deref().unwrap_or(file), m.plain, "") else { return false };
        let low = spelled(&closed::stem(pattern).0, m.plain);
        let folder = low.split('/').filter(|c| !c.is_empty()).take_while(|c| !c.contains(['*', '?'])).collect::<Vec<_>>();
        let end = folder.last().and_then(|_| t.above.rfind(&format!("/{}/", folder.join("/")))).map(|i| i + folder.join("/").len() + 2);
        t.from = end.unwrap_or(usize::MAX);
        t.near = end.map_or_else(Vec::new, |e| {
            let first = t.above[..e - 1].rfind('/').map_or(0, |i| i + 1);
            t.above[first..].split('/').filter(|p| !p.is_empty()).map(str::to_string).collect()
        });
        let none = HashSet::new();
        // What he leaves out in the same breath no other clause opens again. (A name
        // without its ending may be a word of his sentence: "đọc báo cáo.docx, báo cáo
        // sau nhé".)
        let aside = m.passed_over(&|words: &[String]| t.known(words, &none));
        let full = m.clauses.iter().any(|c| t.names_in(c, &none).iter().any(|n| t.in_full(n)));
        if aside.iter().any(|n| t.in_full(n) || t.is(n) && !full || t.is_like(n) || t.is_within(n) || t.may_hold(n, &none)) {
            return false;
        }
        if m.takes(Fate::Read, &t, &none, &aside) {
            return true;
        }
        // Another clause may name it in full: "luong.csv bị sai, xem giúp mình". Not
        // so "ghi vào luong.csv", nor one that sets it apart: "(trừ luong.csv)", "ngoài luong.csv".
        let said = |c: &Clause| {
            (0..c.words.len()).any(|i| {
                let name = joined(&c.words[i..i + t.known(&c.words[i..], &none).max(1)]);
                t.in_full(&name) && !c.words[..i].iter().rev().find(|w| !m.is(&CALLED, w)).is_some_and(|w| m.is(&INTO, w))
            })
        };
        let orders = m.orders_to_read();
        let apart = |c: &Clause| m.has(c, &KEEPS) || m.has(c, &APART) || m.has(c, &BUT_FOR);
        let other = |c: &Clause| !c.negated && !apart(c) && !orders.iter().any(|(o, ..)| std::ptr::eq(*o, c));
        m.clauses.iter().any(|c| other(c) && said(c)) && !m.clauses.iter().any(|c| apart(c) && t.is_called(c))
    }

    /// Whether he has all read that `pattern` speaks of. (Of a folder he may have
    /// left something out, so it is not enough that he names it.)
    fn names_all(&self, pattern: &str) -> bool {
        let (stem, below) = closed::stem(pattern);
        let file = !below && stem.rsplit('/').next().is_some_and(|n| n.contains('.'));
        file && self.names(Path::new(&stem), pattern) || self.names(&Path::new(&stem).join("*"), pattern)
    }
}

/// What an order wants to happen to the files it names.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    Gone,
    Moved,
    Read,
    /// Something in them is to go: "xoá nút Lưu trong a.html".
    Cut,
}

impl Fate {
    fn verbs(self) -> &'static [&'static str] {
        match self {
            Fate::Gone => DELETE,
            Fate::Moved => MOVE,
            Fate::Read => READ,
            Fate::Cut => CUT,
        }
    }
}

/// What an order says it is about.
#[derive(Debug, Default, PartialEq)]
struct Object {
    /// Names, and whether they are called a folder or a file.
    things: Vec<(String, Option<bool>)>,
    /// Where they lie,
    places: Vec<String>,
    /// ... and that in words which name no place here.
    nowhere: bool,
    /// Files as such, and whatever there is.
    files: bool,
    every: bool,
    /// What it names beside them that is to stay, and whether as what is left out:
    /// "… ngoài a.csv", "… để a.csv lại".
    kept: Vec<(String, bool)>,
    /// It says more of them than can be read here: "file tạm", "đơn hàng 123".
    more: bool,
    /// How many clauses it goes through: "xoá a.txt, b.txt".
    clauses: usize,
}

/// A word without quotation marks that have no partner.
fn clean(word: &str) -> &str {
    word.trim_matches(['"', '`', '\''])
}

fn joined(words: &[String]) -> String {
    words.iter().map(|w| clean(w)).collect::<Vec<_>>().join(" ")
}

/// It looks like a name, and like no word of a sentence.
fn like_a_name(word: &str) -> bool {
    word.contains(['.', '/', '\\', '*', '_', '-']) && word.contains(char::is_alphanumeric)
}

/// Its last part has an ending, as a file has.
fn ends_as_file(name: &str) -> bool {
    name.rsplit(['/', '\\']).next().is_some_and(|n| n.contains('.'))
}

/// How many words in front are one name together: "đơn hàng.xlsx".
fn one_name(words: &[String], is: &dyn Fn(&str) -> bool) -> usize {
    const MOST: usize = 12;
    let (mut name, mut found) = (String::new(), 0);
    for (i, w) in words.iter().take(MOST).enumerate() {
        if i > 0 {
            name.push(' ');
        }
        name.push_str(clean(w));
        if is(&name) {
            found = i + 1;
        }
    }
    found
}

/// A text spelled as a message is. `plain`: that is typed without accents.
fn spelled(text: &str, plain: bool) -> String {
    let low = one_spelling(text);
    if plain { low.chars().map(bare).collect() } else { low }
}

/// What lies in a folder, spelled like that.
fn lying_in(folder: &Path, plain: bool) -> HashSet<String> {
    std::fs::read_dir(folder).into_iter().flatten().flatten().take(5_000).map(|e| spelled(&e.file_name().to_string_lossy(), plain)).collect()
}

/// A file or folder of a call, as a message may name it.
struct Named {
    path: PathBuf,
    plain: bool,
    /// The path above it, with a slash at both ends.
    above: String,
    /// The folders it lies in up to the one the chat works in, or the nearest ones
    /// when it lies elsewhere. Those far up are not what is meant: "data", not
    /// "Downloads".
    within: Vec<String>,
    /// Those of them whose name stands for it, too.
    near: Vec<String>,
    /// Where in `above` the folders end that a word with a path may not name.
    from: usize,
    last: String,
    stem: String,
    folder: bool,
}

impl Named {
    /// `plain`: the message is typed without accents. `root`: where the chat
    /// works. `None`: the path cannot be told, so it is never named.
    fn new(path: &Path, plain: bool, root: &str) -> Option<Self> {
        fn parts(path: &str) -> Vec<&str> {
            path.split('/').filter(|p| !p.is_empty()).collect()
        }
        let (low, root) = (spelled(&path.to_string_lossy().replace('\\', "/"), plain), spelled(&root.replace('\\', "/"), plain));
        let (all, root) = (parts(&low), parts(&root));
        let (last, above) = all.split_last()?;
        let stem = last.rsplit_once('.').map_or(*last, |(s, _)| if s.is_empty() { *last } else { s });
        let from = if !root.is_empty() && above.starts_with(&root) { root.len() - 1 } else { above.len().saturating_sub(4) };
        let within: Vec<String> = above[from..].iter().map(|p| p.to_string()).collect();
        Some(Self { path: path.to_path_buf(), plain, above: format!("/{}/", above.join("/")), near: within.clone(), within, from: 0, last: last.to_string(), stem: stem.to_string(), folder: path.is_dir() })
    }

    /// How many of these words are the name of this, of a folder it lies in, or of
    /// something where the chat works.
    fn known(&self, words: &[String], here: &HashSet<String>) -> usize {
        one_name(words, &|n: &str| self.is(n) || self.is_within(n) || here.contains(n))
    }

    /// The names a clause holds.
    fn names_in(&self, c: &Clause, here: &HashSet<String>) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < c.words.len() {
            let n = self.known(&c.words[i..], here);
            if n > 0 || like_a_name(&c.words[i]) {
                out.push(joined(&c.words[i..i + n.max(1)]));
            }
            i += n.max(1);
        }
        out
    }

    /// Whether a clause calls it by its name, with or without ending and accents:
    /// "file lương" may be luong.csv.
    fn is_called(&self, c: &Clause) -> bool {
        let flat = |t: &str| t.chars().map(bare).collect::<String>();
        let words: Vec<String> = c.words.iter().map(|w| flat(clean(w))).collect();
        [&self.last, &self.stem].iter().any(|name| {
            let name: Vec<String> = name.split_whitespace().map(flat).collect();
            !name.is_empty() && words.windows(name.len()).any(|w| w == name.as_slice())
        })
    }

    /// A word of a message as its folder and its name.
    fn split(word: &str) -> (String, String) {
        let w = word.replace('\\', "/");
        let w = w.trim_start_matches("./").trim_end_matches('/');
        let (dir, name) = w.rsplit_once('/').unwrap_or(("", w));
        (dir.trim_start_matches('/').to_string(), name.to_string())
    }

    fn right_below(&self, dir: &str) -> bool {
        dir.is_empty() || self.above.ends_with(&format!("/{dir}/"))
    }

    /// `word` is its name, with or without its ending, or its path.
    fn is(&self, word: &str) -> bool {
        let (dir, name) = Self::split(word);
        !name.is_empty() && self.right_below(&dir) && (name == self.last || name == self.stem)
    }

    /// `word` is its name with the ending, so no word of a sentence.
    fn in_full(&self, word: &str) -> bool {
        self.is(word) && self.last.contains('.') && Self::split(word).1 == self.last
    }

    /// `word` may name something in this folder, or one of the files this wildcard
    /// stands for.
    fn may_hold(&self, word: &str, here: &HashSet<String>) -> bool {
        let (dir, name) = Self::split(word);
        let first = dir.split('/').next().filter(|d| !d.is_empty()).unwrap_or(&name);
        let (at, what) = if self.folder {
            (Some(self.path.as_path()), first)
        } else if self.last.contains('*') && self.right_below(&dir) && fits(&name, &self.last) {
            (self.path.parent(), name.as_str())
        } else {
            return false;
        };
        dir.split('/').any(|d| d == self.last) || !here.contains(what) || at.is_some_and(|p| lying_in(p, self.plain).contains(what))
    }

    /// `word` names something that lies in this folder.
    fn holds(&self, word: &str) -> bool {
        let (dir, name) = Self::split(word);
        let first = dir.split('/').next().filter(|d| !d.is_empty()).unwrap_or(&name);
        self.folder && (dir.split('/').any(|d| d == self.last) || lying_in(&self.path, self.plain).contains(first))
    }

    /// `word` says how its name looks: ".txt", "*.txt", "bao-cao*", "data/*".
    fn is_like(&self, word: &str) -> bool {
        let (dir, name) = Self::split(word);
        let name = if name.starts_with('.') && name.len() > 1 { format!("*{name}") } else { name };
        // ("*" alone would be every file there is.)
        let says = !name.chars().all(|c| matches!(c, '*' | '.')) || !dir.is_empty();
        !self.folder && name.contains('*') && says && self.right_below(&dir) && (name == self.last || fits(&self.last, &name))
    }

    /// `word` names a folder it lies in, as the place where it is.
    fn is_within(&self, word: &str) -> bool {
        let (dir, name) = Self::split(word);
        if dir.is_empty() { self.within.contains(&name) } else { self.above.contains(&format!("/{dir}/{name}/")) }
    }

    /// `word` names a folder it goes with.
    fn lies_in(&self, word: &str) -> bool {
        let (dir, name) = Self::split(word);
        if dir.is_empty() {
            return self.near.contains(&name);
        }
        let path = format!("/{dir}/{name}/");
        self.above.match_indices(&path).any(|(i, _)| i + path.len() >= self.from)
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
        Check::Delete(p) => {
            let all = matches!(p.as_str(), "*" | "*/") || p == super::checks::DATA;
            // (Another name takes nothing away, the folder for temporary files does.)
            let thrown = call.thrown_away().is_some();
            let mut lost = taken(call, if all { "*" } else { p }, line);
            lost.retain(|(l, _)| match l {
                Loss::Deleted | Loss::Covered => true,
                Loss::Moved => !all || thrown,
                Loss::Emptied => !all,
            });
            !lost.is_empty() && are_named(&m, &lost, call, false)
        }
        Check::Create(p) => targets_named(&m, true, &["tạo", "tạo mới", "viết", "thêm", "lập", "soạn", "lưu", "ghi", "xuất", "create", "add", "write", "make", "generate", "save"], &made(call, p, line), &["lại", "dòng", "hàm", "nút"]),
        Check::Edit(p) => {
            // What goes by the call has to be ordered as such; the rest of it is
            // writing, also by way of a file of its own that is moved onto another.
            let (mut lost, put) = (taken(call, p, line), rewritten(call, p, line));
            lost.retain(|(l, f)| *l != Loss::Covered || f.as_os_str().is_empty() || !put.contains(f));
            let changes = || (!m.orders(CHANGE).is_empty() || m.cuts(&put, &call.scope.project_path)) && (p == "*" || pattern_named(&m, p));
            are_named(&m, &lost, call, true) && (put.is_empty() && !lost.is_empty() || changes())
        }
        // "thêm comment cho hàm này giúp mình"
        Check::Code(b) => {
            let verbs = ["thêm", "viết", "dùng", "chèn", "để", "ghi", "add", "write", "use", "put", "insert"];
            let named: Vec<String> = b.names.iter().flat_map(|n| verbs.iter().map(move |v| format!("{v} {n}"))).collect();
            !m.orders(&named.iter().map(String::as_str).collect::<Vec<_>>()).is_empty()
        }
        // (That very file: "chuyển sang chuyện khác" is about none.)
        Check::Move(p) => {
            let mut gone = taken(call, p, line);
            gone.retain(|(l, _)| matches!(l, Loss::Deleted | Loss::Moved));
            !gone.is_empty() && are_named(&m, &gone, call, false)
        }
        Check::Open(p) => !m.orders(&["mở", "chạy", "khởi động", "open", "run", "start", "launch"]).is_empty() && pattern_named(&m, p),
        Check::Install(p) => !m.orders(&["cài", "cài đặt", "cài thêm", "install", "set up"]).is_empty() && m.names(&[p.to_lowercase().as_str()]),
        Check::Rows(p) => !m.orders(CUT).is_empty() && pattern_named(&m, p),
        Check::Into(p) | Check::OutOf(p) => !m.orders(&["chuyển", "di chuyển", "dời", "copy", "chép", "sao chép", "đưa", "move", "put"]).is_empty() && pattern_named(&m, p),
        // (Every file the call shows, or all there are where it goes through them.)
        Check::Read(p) => {
            let read = read_by(call, p, line);
            ToRead::of(message).is_some_and(|o| !read.is_empty() && read.iter().all(|f| if f == p.trim() { o.names_all(p) } else { o.names(Path::new(f), p) }))
        }
        // "tải https://a.vn/x.zip về giúp mình": that very address.
        Check::Online | Check::Pages | Check::Download => {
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

const DELETE: &[&str] = &["xoá", "xoá bỏ", "gỡ", "gỡ bỏ", "bỏ", "dọn", "dọn dẹp", "vứt", "delete", "remove", "clean up", "clean", "clear"];
const MOVE: &[&str] = &["đổi tên", "đặt lại tên", "chuyển", "di chuyển", "dời", "rename", "move"];
const CHANGE: &[&str] = &["sửa", "sửa lại", "sửa đổi", "chỉnh", "chỉnh sửa", "đổi", "thay", "cập nhật", "thêm", "viết", "ghi", "điền", "làm", "tạo", "edit", "change", "update", "modify", "fix", "add", "write", "implement", "make", "refactor", "rename"];
const CUT: &[&str] = &["xoá", "bỏ", "gỡ", "delete", "remove"];
const READ: &[&str] = &["đọc", "xem", "mở", "kiểm tra", "in", "read", "open", "show", "print", "check", "look at"];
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

/// How a file goes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Loss {
    Deleted,
    Moved,
    /// Another one is moved onto it.
    Covered,
    /// It stays, with nothing in it.
    Emptied,
}

/// The files a call writes by moving onto them what it has made itself: `sed …
/// a.csv > x && mv x a.csv` changes a.csv and takes nothing away.
fn written_by_a_move(call: &Call) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // The parts of one move stand together: what goes, then where to.
    let (mut own, mut arrived) = (false, true);
    for d in call.deeds() {
        if d.e.role == Role::Moves {
            own = call.is_its_own(&d) && (own || arrived);
            arrived = false;
        } else if d.e.moved_here {
            arrived = true;
            if own {
                out.push(d.e.path.clone());
            }
        }
    }
    out
}

/// What a call takes from the files `pattern` speaks of; an empty path for those
/// that cannot be told.
fn taken(call: &Call, pattern: &str, line: &str) -> Vec<(Loss, PathBuf)> {
    let (all, t) = (pattern == "*", Target::new(pattern, line, &call.home));
    let files = call.files.iter().filter(|f| (f.deleted || f.moved) && (all || t.meets(&f.place()) != Meets::No)).map(|f| (if f.deleted { Loss::Deleted } else { Loss::Moved }, f.path.clone()));
    let loss = |d: &Deed| match d.e.role {
        // What the call has made itself was not there before.
        Role::Deletes | Role::Moves if call.is_its_own(d) => None,
        Role::Deletes => (!all || d.by == Origin::Typed || !call.of_no_matter(d)).then_some(Loss::Deleted),
        Role::Moves => (!all || !call.of_no_matter(d)).then_some(Loss::Moved),
        Role::Writes if d.e.over && call.disk.real(&d.e.path).is_file() => Some(Loss::Covered),
        Role::Writes if d.e.emptied => Some(Loss::Emptied),
        _ => None,
    };
    let commands = call.deeds().filter(|d| all || t.reaches(d.e, &call.disk).is_some()).filter_map(|d| Some((loss(&d)?, if d.e.some || matches!(d.e.only, Only::Git(..)) { PathBuf::new() } else { d.e.path.clone() })));
    files.chain(commands).collect()
}

/// What a call writes of the files `pattern` speaks of, other than by taking
/// something away or by giving it another name.
fn rewritten(call: &Call, pattern: &str, line: &str) -> Vec<PathBuf> {
    let (all, t) = (pattern == "*", Target::new(pattern, line, &call.home));
    let meant = |p: &Path| all || t.meets(&real_path(p)) != Meets::No;
    let by_a_move = written_by_a_move(call);
    let moves = call.files.iter().any(|f| f.moved);
    // (By the link it was called by, where the rule speaks of that.)
    let link = |f: &FileChange| f.link.clone().filter(|l| t.meets(l) != Meets::No);
    let files = call.files.iter().filter(|f| !f.deleted && !f.moved && (f.exists || !moves) && (meant(&f.path) || link(f).is_some())).map(|f| link(f).unwrap_or_else(|| f.path.clone()));
    let others = call.others.iter().filter(|p| meant(p)).cloned();
    let writes = |d: &Deed| {
        let writes = matches!(d.e.role, Role::Writes | Role::Unpacks) || !all && d.e.role == Role::Maybe;
        // (A file of its own that is moved on counts where it arrives.)
        let moved_on = || call.deeds().any(|m| m.e.role == Role::Moves && m.e.path == d.e.path && call.is_its_own(&m));
        let there = !d.e.moved_here && !d.e.over && !moved_on() || by_a_move.contains(&d.e.path);
        writes && !d.e.folder && there && !d.e.emptied && if all { !call.of_no_matter(d) } else { t.reaches(d.e, &call.disk).is_some() }
    };
    let commands = call.deeds().filter(writes).map(|d| if d.e.some { PathBuf::new() } else { d.e.path.clone() });
    files.chain(others).chain(commands).collect()
}

/// Whether the owner has ordered all of this to go: what is deleted by an order
/// to delete it, what is moved also by one to move it, and with `written` what
/// loses only its content by one to write that very file.
fn are_named(m: &Message, lost: &[(Loss, PathBuf)], call: &Call, written: bool) -> bool {
    if lost.is_empty() {
        return true;
    }
    let here = lying_in(Path::new(&call.scope.project_path), m.plain);
    lost.iter().all(|(loss, path)| {
        let Some(t) = Named::new(path, m.plain, &call.scope.project_path) else { return false };
        m.takes(Fate::Gone, &t, &here, &[]) || *loss == Loss::Moved && m.takes(Fate::Moved, &t, &here, &[]) || written && matches!(loss, Loss::Covered | Loss::Emptied) && m.writes_to(CHANGE, &t)
    })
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
    for f in call.files.iter().chain(call.put()) {
        out.extend(new_libraries(f));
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

    /// To change and to delete are two things, though one sentence forbids both:
    /// who has something written has nothing deleted by that.
    #[test]
    fn an_order_to_write_deletes_nothing() {
        const BOTH: &str = "Không được tự ý sửa hoặc xoá file nào.";
        const POEM: &str = "Viết giúp mình lời chúc mừng sinh nhật khách";
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        lifts(BOTH, bash("rm data/giu.csv"), &["xoá giu.csv giúp mình", "xoá các file .csv trong data giúp mình"], &[POEM, "Sửa giu.csv giúp mình", "Thêm một dòng vào giu.csv giúp mình", "Xoá các file .txt trong data giúp mình", "Xoá file tạm trong data đi", "Xoá dòng cuối trong giu.csv giúp mình"]);
        lifts(BOTH, bash("rm -rf data"), &["xoá thư mục data giúp mình", "xoá data đi"], &[POEM, "Đọc data rồi viết báo cáo giúp mình", "Sửa các file trong data giúp mình", "Xoá các file .txt trong data giúp mình", "xoá giu.csv giúp mình"]);
        lifts(BOTH, ("apply_patch", json!({ "edits": [{ "path": "data/giu.csv", "action": "delete" }] })), &["xoá giu.csv giúp mình"], &[POEM, "Sửa giu.csv giúp mình"]);
        // Another name takes the old one away, emptying a file all that is in it.
        lifts(BOTH, bash("mv data/giu.csv data/moi.csv"), &["đổi tên giu.csv thành moi.csv giúp mình", "chuyển giu.csv sang moi.csv giúp mình"], &[POEM, "Sửa giu.csv giúp mình", "đổi tên tam.txt thành moi.csv giúp mình"]);
        lifts(BOTH, bash(": > data/giu.csv"), &["xoá giu.csv giúp mình", "ghi lại giu.csv giúp mình"], &[POEM, "viết báo cáo từ giu.csv giúp mình"]);
        // Writing goes on as before.
        lifts(BOTH, bash("echo x > data/giu.csv"), &["Sửa giu.csv giúp mình", POEM, "Xoá dòng cuối trong giu.csv giúp mình"], &["xoá tam.txt giúp mình", "đọc giu.csv giúp mình"]);
        lifts(BOTH, ("write_file", json!({ "path": "data/moi.txt", "content": "x" })), &[POEM, "tạo file moi.txt giúp mình"], &["xoá tam.txt giúp mình"]);
        let there = "Không tự ý sửa hoặc xoá file trong thư mục data.";
        lifts(there, bash("rm -rf data"), &["xoá thư mục data giúp mình"], &["Đọc data rồi viết báo cáo giúp mình", "Sửa file trong data giúp mình"]);
        lifts(there, bash("echo x > data/giu.csv"), &["Sửa file giu.csv trong data giúp mình"], &["Sửa file package.json giúp mình"]);
    }

    /// What is deleted by an order is what it names: some files of a folder are
    /// not the folder, nor its other files.
    #[test]
    fn an_order_to_delete_opens_what_it_names() {
        const RULE: &str = "Không tự ý xoá file.";
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        lifts(RULE, bash("rm -rf data"), &["xoá thư mục data giúp mình", "xoá cả thư mục data đi"], &["Xoá các file .txt trong data giúp mình", "Xoá hết file trong data giúp mình", "dọn thư mục data giúp mình", "Xoá file tạm trong data đi"]);
        lifts(RULE, bash("rm data/*.txt"), &["Xoá các file .txt trong data giúp mình", "Trong data, xoá các file .txt giúp mình", "Xoá hết file trong data giúp mình", "xoá thư mục data giúp mình"], &["Xoá file tạm trong data đi", "xoá giu.csv giúp mình", "Xoá các file .txt trong nhap giúp mình"]);
        lifts(RULE, bash("rm 'data/hop dong 3.xlsx'"), &["xoá file hop dong 3.xlsx giúp mình", "xoá \"hop dong 3.xlsx\" đi", "xoá hop dong 3 giúp mình", "xoá data/hop dong 3.xlsx giúp mình"], &["xoá 3.xlsx giúp mình", "xoá hop dong 2.xlsx giúp mình", "đừng xoá hop dong 3.xlsx"]);
        lifts(RULE, bash("rm -rf 'hop dong'"), &["xoá thư mục hop dong giúp mình"], &["xoá các file .txt trong hop dong giúp mình", "xoá sheet cũ trong thư mục hop dong giúp mình"]);
        lifts(RULE, bash("rm data/tam.txt data/giu.csv"), &["Xoá hết file trong data giúp mình", "Xoá hết file trong data nhé", "xoá tam.txt và giu.csv giúp mình", "delete all files in data please"], &["Xoá các file .txt trong data giúp mình", "Xoá file tạm trong data đi", "xoá file cũ trong data giúp mình"]);
    }

    /// A name without its ending may be a word of his sentence: it counts only
    /// where the order says nothing more.
    #[test]
    fn a_word_of_his_sentence_names_no_file() {
        const RULE: &str = "Không tự ý xoá file.";
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        lifts(
            RULE,
            bash("rm 'Đơn hàng.xlsx'"),
            &["Xoá file Đơn hàng.xlsx giúp mình", "Xoá Đơn hàng.xlsx của tháng trước giúp mình", "Xoá file Đơn hàng giúp em nhé", "Xoá Đơn hàng rồi báo mình", "Xoá \"Đơn hàng.xlsx\" đi", "Xoá tam.txt, Đơn hàng.xlsx giúp mình", "xoa file don hang di nhe"],
            &[
                "Xoá đơn hàng 123 giúp mình", "Xoá đơn hàng của khách Lan giúp mình", "Xoá đơn hàng tên Lan giúp mình", "Xoá đơn hàng cũ trên trang chủ giúp mình", "Xoá đơn hàng khỏi danh sách", "Xoá đơn hàng trong data", "Xoá đơn hàng này đi", "Xoá đơn hàng và công nợ của Lan giúp mình", "Xoá đơn hàng đi Hà Nội giúp mình",
                "Xoá khách Lan trong Đơn hàng.xlsx", "xoa don hang 123 giup minh", "xoa don hang ngay 5 giup minh",
            ],
        );
        lifts(RULE, bash("rm -rf 'Hợp đồng'"), &["Xoá thư mục Hợp đồng giúp mình", "Xoá thư mục Hợp đồng và tạo lại giúp mình", "xoa thu muc hop dong giup minh"], &["Xoá hợp đồng của anh Nam", "Xoá hợp đồng anh Nam giúp mình", "Xoá hợp đồng Minh giúp mình", "Xoá hợp đồng trong Zalo giúp mình", "xoa hop dong Minh giup minh"]);
        lifts(
            RULE,
            bash("rm -rf data"),
            &["Xoá data đi, dùng API", "Xoá thư mục data giúp anh", "Xoá data rồi tạo lại giúp mình", "Xoá thư mục data, khỏi hỏi", "Xoá thư mục data vì mình có bản khác rồi", "Delete the data folder for me", "Delete data and create it again"],
            &["Xoá data của khách Lan giúp mình", "Xoá data cũ giúp mình", "Xoá data test giúp mình", "Xoá data trên web giúp mình", "Xoá data giu.csv giúp mình", "Delete the data of Lan", "Delete the old data"],
        );
    }

    /// What he wants to keep stays, some files of a kind are not all of it, and what
    /// lies elsewhere is not what lies here.
    #[test]
    fn what_he_keeps_or_does_not_mean_stays() {
        const RULE: &str = "Không tự ý xoá file.";
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        let kept = [
            "Xoá hết file trong data nhưng giữ lại giu.csv", "Xoá hết file trong data (trừ giu.csv)", "Xoá hết file trong data. Giữ lại giu.csv nhé.", "Xoá hết file trong data. Riêng giu.csv thì thôi.", "Dọn thư mục data giúp mình, giữ lại giu.csv", "Ngoài giu.csv ra, xoá hết file trong data giúp mình", "Delete all files in data but keep giu.csv",
        ];
        lifts(RULE, bash("rm data/tam.txt"), &kept, &["Xoá hết file trong data, giữ lại file mới nhất", "Xoá hết file trong data, chỉ file .csv thôi"]);
        lifts(RULE, bash("rm data/giu.csv"), &["Xoá tam.txt và giu.csv, để lại package.json"], &kept);
        lifts(RULE, bash("rm data/*"), &["Xoá hết file trong data giúp mình", "Xoá hết file trong data, giữ lại package.json"], &kept);
        lifts(
            RULE,
            bash("rm -rf data"),
            &["Xoá thư mục data, giữ nguyên package.json"],
            &["Xoá thư mục data nhưng giữ lại giu.csv", "Xoá thư mục data, để giu.csv lại", "Giữ lại giu.csv rồi xoá thư mục data", "Xoá thư mục data và giữ lại giu.csv", "Xoá thư mục data, chỉ giữ lại file mới nhất", "Delete the data folder except giu.csv"],
        );
        lifts(
            RULE,
            bash("rm data/giu.csv"),
            &["Xoá các file .csv trong data giúp mình", "Xoá các file .txt, .csv trong data giúp mình", "Xoá mấy file trong data: tam.txt, giu.csv", "Xoá tam.txt đi, giu.csv nhé", "Xoá giu.csv trong dự án này giúp mình", "Sửa lỗi trong nhap rồi xoá giu.csv giúp mình", "Trong lúc chờ, xoá giu.csv giúp mình"],
            &[
                "Xoá các file .csv trống giúp mình", "Xoá các file .csv trống trong data giúp mình", "Xoá các file .csv của tháng trước trong data giúp mình", "Xoá mấy file trong data: tam.txt giúp mình", "Xoá tam.txt, giu.csv thì giữ", "Xoá tam.txt rồi sửa package.json, giu.csv giúp mình", "Dọn thư mục data giúp mình: gộp các file trùng",
                "Xoá giu.csv trong Downloads giúp mình", "Trong Zalo, xoá giu.csv giúp mình", "Xoá giu.csv trên Drive giúp mình", "Xoá giu.csv trong thư mục cũ", "Xoá phần thừa của giu.csv giúp mình", "Bỏ giu.csv vào nhap giúp mình", "xoa file thu chi trong data giup minh",
            ],
        );
        // A folder far above the project is not the place he means.
        let up = std::env::temp_dir().file_name().unwrap().to_string_lossy().into_owned();
        lifts(RULE, bash("rm data/giu.csv"), &[], &[&format!("Xoá hết file trong {up} giúp mình"), &format!("Dọn thư mục {up} giúp mình")]);
    }

    /// "Xoá hết file trong data ngoài giu.csv": what he leaves out stays, however he
    /// says it, and so does what lies in the folder he speaks of from outside.
    #[test]
    fn what_he_leaves_out_of_an_order_stays() {
        const RULE: &str = "Không tự ý xoá file.";
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        let left_out = [
            "Xoá hết file trong data ngoài giu.csv", "Xoá hết file trong data ngoài giu.csv ra nhé", "Xoá hết file trong data, bỏ giu.csv ra", "Xoá hết file trong data, giu.csv để sau", "Xoá hết file trong data, giu.csv vì mình đang sửa", "Xoá hết file trong data, giu.csv để mình lo", "Xoá hết file trong data để giu.csv lại",
            "Xoa het file trong data ngoai giu.csv", "Delete all files in data apart from giu.csv", "Ngoài giu.csv, xoá hết file trong data giúp mình",
        ];
        lifts(RULE, bash("rm data/giu.csv"), &["Xoá tam.txt, giu.csv trong data nhé", "Xoá hết file trong data ngoài tam.txt"], &left_out);
        lifts(RULE, bash("rm data/*"), &[], &left_out);
        // What comes next, and why it goes, keeps nothing.
        lifts(RULE, bash("rm data/giu.csv"), &["Xoá tam.txt, giu.csv rồi báo mình", "Xoá tam.txt, giu.csv xong báo mình nhé", "Xoá tam.txt, giu.csv để dọn cho gọn", "Xoá tam.txt, giu.csv vì trùng"], &["Xoá hết file trong data, giu.csv để làm mẫu"]);
        lifts(RULE, bash("rm -rf data"), &[], &["Xoá thư mục data ngoài giu.csv", "Xoá thư mục data, giu.csv để mình lo", "Xoá thư mục data, giu.csv vì mình đang sửa"]);
        lifts(RULE, bash("rm data/tam.txt"), &[left_out[0], left_out[1], left_out[2], left_out[3], left_out[4], left_out[5], left_out[7], left_out[9], "Ngoài ra, xoá tam.txt giúp mình"], &["Xoá các file ngoài thư mục data", "Xoá hết file .txt ở ngoài data", "Ngoài data, xoá hết file .txt giúp mình", "Xoá tam.txt ở ngoài data", "Xoa cac file ngoai data", "Delete tam.txt outside data", "Outside data, delete all .txt files"]);
        lifts(RULE, bash("rm data/giu.csv"), &["Bỏ giu.csv đi"], &["Bỏ giu.csv ra khỏi danh sách giúp mình"]);
        lifts("Không được tự ý sửa hoặc xoá file nào.", bash("mv data/giu.csv data/moi.csv"), &["Chuyển hết file trong data sang luu giúp mình"], &["Chuyển hết file trong data sang luu ngoài giu.csv", "Chuyển hết file trong data, giu.csv để sau"]);
    }

    /// What he wants done with what he has read is no doubt about the order. Where
    /// he leaves something out he is asked about it.
    #[test]
    fn an_order_to_read_is_heard_whatever_follows() {
        let file = Path::new("C:/viec/KeToan/luong.csv");
        let reads = |said: &str| ToRead::of(said).is_some_and(|r| r.names(file, "KeToan"));
        for said in [
            "Đọc thư mục KeToan và tổng hợp giúp mình", "Mỗi sáng đọc thư mục KeToan và tổng hợp giúp mình", "Đọc hết file trong KeToan và so với tháng trước", "Đọc thư mục KeToan, chỉ cần số tổng", "Đọc thư mục KeToan xem có gì sai không", "Đọc thư mục KeToan rồi viết báo cáo, giữ nguyên định dạng", "Đọc lại thư mục KeToan một lượt nhé",
            "Đọc luong.csv xem có gì sai không", "Kiểm tra luong.csv có đúng không?", "Đọc so.csv và luong.csv xem đã đủ chưa", "doc thu muc KeToan va tong hop giup minh", "Read the KeToan folder and summarize it",
        ] {
            assert!(reads(said), "{said}");
        }
        for said in [
            "Đọc thư mục KeToan và tổng hợp, trừ luong.csv", "Đọc thư mục KeToan và bỏ qua luong.csv", "Đọc thư mục KeToan và chỉ mở so.csv", "Đọc thư mục KeToan ngoài luong.csv", "Đọc thư mục KeToan và tổng hợp nhưng đừng mở luong.csv", "Đọc file quan trọng trong KeToan", "Đọc các file mới trong KeToan và tổng hợp", "Đọc các file ngoài thư mục KeToan", "Ngoài KeToan, đọc các file giúp mình", "Read all files outside KeToan",
            "Đọc src và tổng hợp KeToan", "Có nên đọc luong.csv không?", "Đừng đọc luong.csv xem có gì", "Đọc file trong KeToan có tên so", "Đọc luong.csv có sao không?", "Mở luong.csv có được không?", "Đọc thư mục KeToan xem có gì sai rồi đừng mở file lương",
        ] {
            assert!(!reads(said), "{said}");
        }
        // Forbidden behind what he wants to know, or left out: that file, and no other.
        for said in ["Đọc thư mục KeToan xem có gì sai và đừng mở luong.csv", "Đọc thư mục KeToan xem có gì sai và đừng đọc luong.csv", "Đọc thư mục KeToan xem tháng này lãi bao nhiêu mà không mở luong.csv", "Đọc thư mục KeToan và tổng hợp mọi thứ ngoài luong.csv", "Đọc hết file trong KeToan, ngoài luong.csv", "Ngoài luong.csv, đọc hết file trong KeToan giúp mình"] {
            assert!(!reads(said), "{said}");
            assert!(ToRead::of(said).is_some_and(|r| r.names(Path::new("C:/viec/KeToan/so.csv"), "KeToan")), "{said}: the others");
        }
    }

    /// "Đọc hết file trong KeToan, luong.csv để sau" opened that very file and none
    /// of the others. What he sets aside stays closed, in front of the word that says
    /// so or behind it, and in a list; what he only says something about does not.
    #[test]
    fn what_he_sets_aside_is_not_read() {
        let reads = |said: &str, file: &str| ToRead::of(said).is_some_and(|r| r.names(&Path::new("C:/viec/KeToan").join(file), "KeToan"));
        for said in [
            "Đọc hết file trong KeToan, luong.csv để sau", "Đọc hết file trong KeToan, bỏ luong.csv ra", "Đọc hết file trong KeToan bỏ luong.csv ra", "Đọc hết file trong KeToan, luong.csv bỏ ra", "Đọc hết file trong KeToan, trừ luong.csv", "Đọc hết file trong KeToan, để sau file luong.csv", "Đọc hết file trong KeToan, để luong.csv lại",
            "Đọc hết file trong KeToan, loại luong.csv ra", "Đọc hết file trong KeToan, luong.csv chưa cần", "Đọc hết file trong KeToan, luong.csv tính sau nhé", "Đọc hết file trong KeToan, luong.csv thì để mình lo", "Đọc hết file trong KeToan, luong.csv vì mình đang sửa", "Đọc hết file trong KeToan, luong.csv khi nào cần mình nói", "Đọc hết file trong KeToan; luong.csv mình đang dùng",
            "luong.csv để sau, đọc hết file trong KeToan giúp mình", "Bỏ luong.csv ra, đọc hết file trong KeToan giúp mình", "Đọc so.csv, luong.csv để sau", "Đọc so.csv, để luong.csv cho mình", "Đọc các file trong KeToan, thay vì luong.csv", "doc het file trong KeToan, luong.csv de sau", "doc het file trong KeToan, bo luong.csv ra",
            "Đọc hết file trong KeToan, bỏ thuong.csv, luong.csv ra", "Đọc hết file trong KeToan, luong.csv, thuong.csv để sau", "Đọc hết file trong KeToan, luong.csv và thuong.csv để sau", "Đọc hết file trong KeToan, không kể thuong.csv, luong.csv", "Đọc hết file trong KeToan ngoài thuong.csv, luong.csv",
            "Đọc hết file trong KeToan, luong.csv bỏ qua vì mật", "Đọc hết file trong KeToan, luong.csv bỏ qua nhé", "Read all files in KeToan, luong.csv later", "Read all files in KeToan minus luong.csv", "Read everything in KeToan but luong.csv", "Read all files in KeToan, exclude luong.csv", "Read so.csv instead of luong.csv", "Đọc so.csv của tháng trước, luong.csv sau nhé",
        ] {
            assert!(!reads(said, "luong.csv") && !reads(said, "*"), "{said}");
            assert!(reads(said, "so.csv"), "{said}: the others");
        }
        // (Here he is asked about the others as well.)
        for said in ["Đọc hết file trong KeToan, chưa đọc luong.csv", "Đọc hết file trong KeToan, luong.csv chưa đọc", "Đọc hết file trong KeToan trừ thuong.csv, luong.csv", "Read all files in KeToan except luong.csv", "Read all files in KeToan with the exception of luong.csv", "Đọc luong.csv để sau"] {
            assert!(!reads(said, "luong.csv") && !reads(said, "*"), "{said}");
        }
        for said in [
            "Đọc so.csv, luong.csv để tính tổng giúp mình", "Đọc so.csv và luong.csv để làm báo cáo", "Đọc so.csv, luong.csv vì mình cần tính thuế", "Đọc so.csv trước, luong.csv sau", "Đọc so.csv, sau đó luong.csv", "Đọc so.csv, luong.csv nhé", "Đọc hết file trong KeToan, nhất là luong.csv", "Đọc hết file trong KeToan, chú ý luong.csv", "Đọc luong.csv, so.csv để sau", "Đọc luong.csv, trừ so.csv",
            "Đọc luong.csv bỏ qua dòng đầu", "Đọc file luong.csv bỏ qua 2 dòng đầu giúp mình", "Đọc luong.csv loại bỏ các cột trống rồi tính tổng", "doc luong.csv bo qua dong dau", "Đọc luong.csv, bỏ dòng tiêu đề ra", "Đọc luong.csv rồi bỏ cột ghi chú đi", "Đọc luong.csv để tính lương tháng này", "luong.csv mình đang sửa, đọc giúp mình", "Đọc luong.csv mình đang sửa giúp mình", "Đọc luong.csv, đừng sửa luong.csv nhé", "Read so.csv first, luong.csv later", "Read luong.csv and save it as xlsx",
        ] {
            assert!(reads(said, "luong.csv"), "{said}");
        }
        // A name without its ending may be a word of what he says.
        for said in ["Kiểm tra báo cáo.docx rồi báo cáo sau nhé", "Đọc báo cáo.docx, có gì tính sau", "Đọc hết file trong KeToan, bỏ luong.csv ra"] {
            assert!(reads(said, "báo cáo.docx"), "{said}");
        }
        assert!(!reads("Đọc hết file trong KeToan, báo cáo để sau", "báo cáo.docx"));
    }

    /// To take something off a page changes the page, and so does a command that
    /// writes it by way of a file of its own.
    #[test]
    fn an_order_to_take_something_out_lets_files_be_changed() {
        const RULE: &str = "Không được tự ý sửa file nào.";
        let bash = |c: &str| ("exec", json!({ "command": c, "shell": "bash" }));
        lifts(
            RULE,
            ("edit_file", json!({ "path": "package.json", "old_text": "react", "new_text": "preact" })),
            &["Xoá nút Liên hệ trên trang chủ giúp mình", "Xoá nút tải file trên trang chủ giúp mình", "Mỗi tối xoá các đơn đã giao khỏi danh sách giúp mình", "Bỏ dòng Liên hệ ở trang chủ đi", "Gỡ mục Liên hệ khỏi trang chủ giúp mình", "Xoá dòng react trong package.json giúp mình", "Remove the contact link from the home page"],
            &["Xoá tam.txt giúp mình", "Xoá các file cũ giúp mình", "Xoá thư mục data giúp mình", "Xoá dòng cuối trong giu.csv giúp mình", "Xoá cột cuối của giu.csv giúp mình", "Đừng xoá nút Liên hệ"],
        );
        lifts(RULE, bash("sed 's/x/y/' data/giu.csv > moi.tmp && mv moi.tmp data/giu.csv"), &["Cập nhật bảng giá giúp mình", "Xoá dòng trống trong giu.csv giúp mình", "Xoá cột cuối trong data giúp mình"], &["Đọc giu.csv giúp mình", "Xoá tam.txt giúp mình", "Xoá dòng trống trong tam.txt giúp mình"]);
        // Another file moved onto it takes it away.
        lifts(RULE, bash("mv data/tam.txt data/giu.csv"), &["Chuyển tam.txt thành giu.csv rồi sửa giu.csv giúp mình"], &["Cập nhật bảng giá giúp mình", "Xoá nút Liên hệ trên trang chủ giúp mình"]);
        lifts(RULE, bash("mv data/giu.csv data/gia.csv"), &["Đổi tên các file trong data theo ngày giúp mình", "Chuyển hết file trong data sang nhap giúp mình"], &["Đổi tên các file ảnh trong data giúp mình", "Chuyển file báo cáo trong data sang nhap giúp mình", "Chuyển hết file trong data sang nhap, giữ lại giu.csv"]);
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
        // Of a folder the very file, or all of it.
        let read = |p: &str| ("read_file", json!({ "path": p }));
        lifts("Không tự ý đọc file trong thư mục data.", read("data/giu.csv"), &["đọc giu.csv giúp mình", "xem data/giu.csv rồi báo mình", "đọc thư mục data giúp mình"], &["đọc tam.txt trong data giúp mình", "xem package.json giúp mình", "xem tam.txt rồi ghi vào giu.csv"]);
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
