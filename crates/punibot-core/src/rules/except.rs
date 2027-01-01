//! What lets something out of a ban again: "file tạm thì được xoá", "temp
//! files are fine", "nếu tôi bảo thì được", behind a comma, in brackets, in
//! the next sentence or in another line of the list.
//!
//! Both mistakes cost something. An exception nobody sees stops work the owner
//! wants; words taken for one that are none ("Không có ngoại lệ.", "Chỉ tôi
//! được push.", "Còn hàng thì mời khách đặt.") turn a ban off. So it has to be
//! a permission, for PUNI, of something the ban closes.

use std::ops::Range;

use super::*;

/// Where such words stand, seen from the ban.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Where {
    /// Right behind it: in its sentence, its brackets or its line.
    Here,
    /// In the next line.
    Next,
    /// In another line of its list: there they have to name what they allow.
    Apart,
}

/// What is allowed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum May {
    /// What is left out by name: "trừ file tạm", "not counting code".
    But,
    /// What stands in front of it: "file tạm thì được", "temp files are fine".
    That,
    /// What a verb says, as bits of [`verb_kind`]: "được xoá", "can be deleted".
    Do(u32),
    /// The same as an order: "file tạm thì xoá luôn".
    Must(u32),
}

/// What is spoken of, as far as that can be told.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Thing {
    Nothing,
    File,
    /// Surely none: "code thừa", "khách quen".
    NoFile,
    Something,
}

/// One permission.
#[derive(Debug, Clone)]
struct Leave {
    may: May,
    /// The words in front of it, and those behind its verb.
    subject: Range<usize>,
    object: Range<usize>,
    /// Where its verb begins.
    verb: Option<usize>,
    /// Somebody else has it: "chỉ tôi được push", "the CI can push".
    other: bool,
}

set!(THEN, "thì");
set!(BUT, "nhưng mà|nhưng|but|tuy nhiên|however");
set!(WHEN, "khi nào|khi|nếu|lúc nào|lúc|trừ khi|sau khi|trước khi|mỗi khi|if|when|whenever|once|after|before|unless|until|while|as long as");
// Permissions that need nothing behind them.
set!(FINE, "được phép|ok|oke|okay|fine|allowed|permitted|acceptable|không sao|thoải mái|tuỳ ý|tự do|vô tư");
// What is allowed stands behind these.
set!(GRANT, "cho phép|allow|allows|permit|permits");
set!(MAY, "được|có thể|can be|may be|can|may");
set!(MUST, "nên|phải|cần|should be|should|must be|must|has to be|have to be|needs to be|need to be");
set!(LEFT_OUT, "không tính|không kể|chưa kể|không bao gồm|không áp dụng|not counting|not including|does not count|doesn't count|do not count|don't count|does not apply|doesn't apply|do not apply|don't apply");
// "Không tính phí", "không kể lý do gì" leave nothing out.
set!(FREE_OF, "phí|tiền|công|điểm|thêm|thuế|vat|lãi|lý do|ai|gì|là|nào|ngày|giờ|lớn|nhỏ|bất kỳ|khi");
set!(EXCEPTED, "riêng|trừ ra|trừ|ngoại trừ|except for|except|excluding|apart from");
// "Riêng tư" is private, "riêng biệt" separate.
set!(PRIVATE, "tư|biệt|lẻ|rẽ");
set!(EXCEPTION, "ngoại lệ|exception|exceptions");
set!(OTHERS, "khác|còn lại|other|others|the rest|rest|else|different");
set!(LINK, "thì|cũng|vẫn|đều");
// "Được tạo tự động", "có thể xoá nhầm" tell what happens.
set!(HAPPENS, "tự động|tự|automatically|bởi|by|từ|from|bằng|nhầm|lỡ|mất|hỏng|accidentally|mistakenly");
// What may stand behind a permission that is complete.
set!(BEHIND, "với|trong|ở|cho|đối với|for|in|on|at|with|under|inside|within|there|here|as|sau|trước|after|before|từ|from|vào|lên|qua|theo|mỗi|ngoài");
set!(PARTICLE, "to|luôn|nhé|nha|ạ|thôi|mà|đấy|đó|cả|too|as well|also|though|still|only|be|tất|hết|ngay|đi|rồi|freely|anytime|directly|trực tiếp|thẳng");
// Words that name nothing.
set!(
    SMALL,
    "thì|cũng|vẫn|đều|là|it's|it|is|are|be|been|was|were|them|they|that's|that|this|these|those|there|which|who|you|bạn|puni|nó|chúng nó|chúng|to|and|và|also|too|as well|mới|việc|điều|cái|như vậy|làm vậy|of|ra|đã|sẽ|có|với|trong|ở|cho|on|in|at|for|with|really|ever|even|always|bao giờ|hề|phải|được|cần"
);
set!(
    PERSON,
    "tôi|mình tôi|một mình tôi|mình|tui|tao|sếp|chủ shop|chủ quán|chủ|giám đốc|admin|admins|quản trị viên|quản trị|quản lý|kế toán trưởng|kế toán|trưởng nhóm|trưởng phòng|nhân viên|thu ngân|thủ kho|người khác|con người|anh|chị|em|cô|chú|khách hàng|khách vip|khách|i|me|we|he|she|owner|user|users|maintainer|maintainers|human|humans|people|person|team|reviewer|reviewers|developer|developers|manager|managers|staff|employees|customer|customers|contributors|accountant|accountants|boss|ci|ci/cd"
);
// "The build can change it": not PUNI either. ("Scripts can be deleted.")
set!(MACHINE, "build|script|scripts|pipeline|bot|generator|tool|server|app|system|windows|hệ thống|máy chủ|chương trình|phần mềm");
set!(
    NO_FILE,
    "code|mã nguồn|mã|comment|comments|chú thích|dòng|đoạn|hàm|function|functions|biến|variable|variables|line|lines|import|imports|chữ|từ|câu|khoảng trắng|dấu|sản phẩm|đơn hàng|đơn|khách hàng|khách|giá|nhánh|branch|branches|commit|commits|row|rows|cột|column|columns|record|records|size|hàng"
);
set!(
    LIKE_FILES,
    "ảnh|hình ảnh|hình|image|images|picture|pictures|photo|photos|video|videos|excel|word|pdf|csv|json|log|logs|cache|backup|backups|bản nháp|bản sao|bản lưu|nháp|draft|drafts|rác|báo cáo|hợp đồng|hoá đơn|bảng|sổ|temp|tmp|temporary|caches|artifact|artifacts|fixture|fixtures|snapshot|snapshots"
);
set!(BRANCHES, "nhánh|branch|branches|pr|prs|pull request|pull requests|merge request|merge requests|mr|mrs");
// Where commands run: what is said of these behind a ban on one speaks of it.
set!(PLACES, "dự án|project|projects|repo|thư mục|folder|test|tests|ci|script|scripts|server|môi trường|environment|nhánh|branch|branches|tag|tags|git|hotfix|hotfixes|lệnh|command|commands");
set!(GIT_PLACES, "dự án|project|projects|repo|nhánh|branch|branches|tag|tags|git|hotfix|hotfixes");
// ("Icon trong app" are pictures on buttons.)
set!(FACES, "emoji|emojis|emoticon|emoticons|icon cảm xúc|biểu tượng cảm xúc|hình cảm xúc|mặt cười");
set!(POSTS, "bài|bài đăng|bài viết|post|posts|caption|facebook|zalo|tiktok|instagram|tin nhắn");
// Of whom or of which, and when: "small fixes are fine".
set!(SOME, "cũ|nhỏ|tạm|legacy|old|existing|small|minor|khách|customer|customers|bài|bài đăng|bài viết|post|posts|cuối tuần|cuối ngày|weekend|weekends");
// What is there already is no new library, and a draft is not sent.
set!(THERE, "có sẵn|sẵn có|hiện có|đã có|đang dùng|đang có|chuẩn|existing|already|installed|built-in|standard|native");
set!(DRAFTS, "nháp|bản nháp|soạn|draft|drafts|drafting");
// "Mọi ngoại lệ phải hỏi tôi."
set!(ASKS, "hỏi|xin phép|duyệt|đồng ý|ask|approval|permission|confirm");
static NO: LazyLock<Set> = LazyLock::new(|| Set::new(&format!("{}|no|none|nobody|no one|nothing|isn't|aren't|wasn't|weren't|won't|without|neither|chẳng|chả|chưa|không ai|không có", group("neg"))));
static FILES: LazyLock<Set> = LazyLock::new(|| Set::new(group("files")));
static DEP: LazyLock<Set> = LazyLock::new(|| Set::new(group("dep")));
static MAIL: LazyLock<Set> = LazyLock::new(|| Set::new(group("mail")));
static MARKDOWN: LazyLock<Set> = LazyLock::new(|| Set::new(group("markdown")));

/// The verb that begins at `at`: its kinds and its end. "Deleted" counts like
/// "delete".
fn verb_at(cx: &Cx, at: usize) -> Option<(u32, usize)> {
    static DONE: LazyLock<Vec<(Set, u32)>> = LazyLock::new(|| {
        [
            ("edited|changed|modified|touched|altered|updated|overwritten|moved|renamed|written to", DO_EDIT),
            ("deleted|removed", DO_DELETE),
            ("read|opened|viewed|shown|printed|accessed", DO_READ),
            ("created|generated|written|made", DO_CREATE | DO_WRITE),
            ("added", DO_CREATE | DO_ADD | DO_WRITE),
            ("used|run|executed|called|started", DO_RUN | DO_WRITE),
            ("installed", DO_ADD | DO_RUN),
            ("sent", DO_SEND),
            ("pushed", DO_PUSH),
            ("committed", DO_COMMIT),
            ("merged|rebased", DO_MERGE),
            ("deployed|published|released", DO_DEPLOY),
            ("mentioned|said", DO_WRITE),
        ]
        .into_iter()
        .map(|(w, k)| (Set::new(w), k))
        .collect()
    });
    let named = KINDS.iter().enumerate().filter_map(|(k, s)| s.at(cx, at).map(|e| (1u32 << k, e)));
    let all: Vec<(u32, usize)> = named.chain(DONE.iter().filter_map(|(s, k)| s.at(cx, at).map(|e| (*k, e)))).collect();
    let end = all.iter().map(|(_, e)| *e).max()?;
    Some((all.iter().filter(|(_, e)| *e == end).fold(0, |k, (b, _)| k | b), end))
}

/// The kinds of verbs that name what a check closes.
fn closed(c: &Check) -> u32 {
    match c {
        Check::Command { pattern, .. } if DEPLOYS.contains(&pattern.as_str()) => DO_RUN | DO_DEPLOY,
        Check::Command { pattern, .. } if matches!(pattern.as_str(), "*" | "git") => DO_RUN | DO_PUSH | DO_COMMIT | DO_MERGE,
        Check::Command { pattern, .. } => pattern.split_whitespace().skip(1).fold(DO_RUN, |k, w| {
            k | match w {
                "push" => DO_PUSH,
                "commit" => DO_COMMIT,
                "merge" | "rebase" => DO_MERGE,
                _ => 0,
            }
        }),
        Check::Branch { step, .. } => match step {
            GitStep::Push => DO_PUSH,
            GitStep::Commit => DO_COMMIT,
            GitStep::Merge => DO_MERGE,
        },
        Check::Edit(_) => DO_EDIT | DO_DELETE,
        Check::Delete(_) | Check::Rows(_) => DO_DELETE,
        Check::Create(_) => DO_CREATE,
        Check::Read(_) | Check::Open(_) => DO_READ,
        Check::Move(_) | Check::Into(_) | Check::OutOf(_) => DO_EDIT,
        Check::Pages => DO_RUN,
        Check::Dependency => DO_ADD | DO_RUN,
        Check::Send => DO_SEND,
        Check::Online | Check::Download => DO_RUN,
        Check::KeepOut(_) => DO_COMMIT,
        Check::Data => DO_DELETE,
        Check::Software | Check::Install(_) => DO_ADD | DO_RUN,
        Check::Tool(_) | Check::NoEmoji | Check::NoMarkdown | Check::Code(_) => DO_RUN | DO_WRITE,
        Check::Phrase(_) | Check::Secret => DO_WRITE,
        // What is not opened is closed.
        Check::OnlyCommands(_) => DO_RUN,
        Check::OnlyEdit(_) => DO_EDIT | DO_DELETE | DO_CREATE,
        _ => 0,
    }
}

// ------------------------------------------------------- the words around it

fn has(cx: &Cx, set: &Set, r: Range<usize>) -> bool {
    r.into_iter().any(|i| set.at(cx, i).is_some())
}

/// Behind words that say nothing.
fn skip(cx: &Cx, mut at: usize) -> usize {
    while let Some(e) = FILLER.at(cx, at).or_else(|| PARTICLE.at(cx, at)) {
        at = e;
    }
    at
}

/// Where a part begins to say something.
fn start(cx: &Cx, mut at: usize, to: usize) -> usize {
    set!(LEADS, "và|and|nhưng mà|nhưng|but|mà|còn|tuy nhiên|however|vậy|so|then|đồng thời|rồi");
    while let Some(e) = FILLER.at(cx, at).or_else(|| LEADS.at(cx, at)).filter(|e| *e <= to) {
        at = e;
    }
    at
}

/// `from..to` without the words that say when: "khi cần thì …".
fn about(cx: &Cx, from: usize, to: usize) -> Range<usize> {
    if WHEN.at(cx, from).is_none() {
        return from..to;
    }
    (from..to).filter_map(|i| THEN.at(cx, i)).find(|e| *e <= to).unwrap_or(to)..to
}

fn thing(cx: &Cx, r: &Range<usize>) -> Thing {
    let mut some = false;
    let mut i = r.start;
    // ("…, khi cần" says when.)
    while i < r.end && WHEN.at(cx, i).is_none() {
        if LIKE_FILES.at(cx, i).is_some() || FILES.at(cx, i).is_some() || path_at(cx, i).is_some() {
            return Thing::File;
        }
        if NO_FILE.at(cx, i).is_some() {
            return Thing::NoFile;
        }
        match SMALL.at(cx, i).or_else(|| FILLER.at(cx, i)).or_else(|| PARTICLE.at(cx, i)) {
            Some(e) => i = e,
            None => {
                some |= !matches!(cx.toks[i], Tok::Sep(_));
                i += 1;
            }
        }
    }
    if some { Thing::Something } else { Thing::Nothing }
}

/// Whether what stands at `i` is denied: "không được", "isn't really allowed",
/// "no file may be deleted", but not "file không dùng nữa thì được".
fn refused(cx: &Cx, from: usize, i: usize) -> bool {
    let from = (from..i).filter_map(|k| THEN.at(cx, k)).filter(|e| *e <= i).max().unwrap_or(from);
    let first = start(cx, from, i);
    (from..i).any(|k| NO.at(cx, k).is_some_and(|e| k == first || (e.min(i)..i).all(|x| SMALL.at(cx, x).is_some() || FILLER.at(cx, x).is_some())))
}

/// Whether the one who may, right in front of `i`, is somebody else than PUNI.
/// `from`: behind what says when ("khi CI xanh thì …"). `acts`: he is said to
/// do it himself ("can push"), as a program may too.
fn somebody(cx: &Cx, from: usize, i: usize, acts: bool) -> bool {
    set!(LINKS, "thì|cũng|vẫn|đều|mới|là người|is|are|am|ever|also|always|only|will|who|that");
    let mut k = i;
    while let Some(j) = (from..k).rev().take(2).find(|j| LINKS.at(cx, *j) == Some(k)) {
        k = j;
    }
    // "Chị Lan được xoá"
    let name = |x: usize| cx.toks[x].word().is_some_and(|w| w.raw.starts_with(char::is_uppercase));
    (from..k).any(|j| {
        let who = PERSON.at(cx, j).or_else(|| MACHINE.at(cx, j).filter(|_| acts));
        who.is_some_and(|e| e == k || e < k && k - e <= 2 && (e..k).all(name))
    })
}

// ------------------------------------------------------- what is allowed

/// Every permission in some words.
fn leaves(cx: &Cx) -> Vec<Leave> {
    let mut n = cx.toks.len();
    while n > 0 && matches!(cx.toks[n - 1], Tok::Sep(_)) {
        n -= 1;
    }
    let mut out = Vec::new();
    // As long as that it says more than one thing.
    if n > 40 {
        return out;
    }
    let mut from = 0;
    while from < n {
        if cx.sep(from).is_some() {
            from += 1;
            continue;
        }
        let to = (from + 1..n).find(|i| cx.sep(*i).is_some_and(|c| c != '/') || BUT.at(cx, *i).is_some()).unwrap_or(n);
        in_part(cx, from, to, n, &mut out);
        from = to;
    }
    // "OK.", "It is fine.": that lets nothing out.
    let when = WHEN.within(cx, 0);
    out.retain(|l| when || thing(cx, &l.subject) != Thing::Nothing || thing(cx, &l.object) != Thing::Nothing);
    out
}

/// The permissions in the words between two signs, `from..to` of `0..n`.
fn in_part(cx: &Cx, from: usize, to: usize, n: usize, out: &mut Vec<Leave>) {
    set!(OUTSIDE, "ngoài");
    set!(WHEREAS, "còn");
    let first = start(cx, from, to);
    if first >= to || has(cx, &OTHERS, from..to) {
        return;
    }
    let verb_in = |a: usize| (a..to).find_map(|i| verb_at(cx, i).filter(|(_, e)| *e <= to).map(|(k, e)| (i, k, e)));
    // "Riêng thư mục web dùng npm", "Trừ file tạm", "Ngoài file tạm ra".
    let outside = OUTSIDE.at(cx, first).filter(|_| cx.toks[to - 1].word().is_some_and(|w| w.bare == "ra"));
    if let Some(e) = EXCEPTED.at(cx, first).or(outside).filter(|e| *e < to && PRIVATE.at(cx, *e).is_none()) {
        let verb = verb_in(e);
        if !verb.map_or_else(|| has(cx, &NO, e..to), |(i, ..)| refused(cx, e, i)) {
            out.push(Leave { may: verb.map_or(May::But, |(_, k, _)| May::Do(k)), subject: about(cx, e, to), object: to..to, verb: verb.map(|(i, ..)| i), other: PERSON.at(cx, skip(cx, e)).is_some() });
        }
        return;
    }
    // "Exception: temp files", but not "No exceptions" or "Exceptions: none".
    if let Some((i, e)) = (first..to).find_map(|i| EXCEPTION.at(cx, i).map(|e| (i, e))) {
        let next = (e..n).find(|k| cx.sep(*k).is_none()).unwrap_or(n);
        if !has(cx, &NO, from..i) && NO.at(cx, next).is_none() && !has(cx, &ASKS, from..n) {
            out.push(Leave { may: May::But, subject: first..i, object: e..n, verb: None, other: false });
        }
        return;
    }
    if let Some((i, e)) = (first..to).find_map(|i| LEFT_OUT.at(cx, i).map(|e| (i, e))) {
        if FREE_OF.at(cx, e).is_none() {
            out.push(Leave { may: May::But, subject: about(cx, first, i), object: e..to, verb: None, other: false });
        }
        return;
    }
    // "…, còn dự án web dùng npm". Alone it says nothing: "còn hàng".
    if has(cx, &WHEREAS, from..first) {
        if let Some((i, k, e)) = verb_in(first).filter(|(i, ..)| !refused(cx, first, *i)) {
            let subject = about(cx, first, i);
            let other = somebody(cx, subject.start, i, false);
            out.push(Leave { may: May::Do(k), subject, object: e..to, verb: Some(i), other });
        }
    }
    // "Chỉ push khi CI xanh."
    if let Some(v) = ONLY.at(cx, first).map(|e| skip(cx, e)) {
        if let Some((k, e)) = verb_at(cx, v).filter(|(_, e)| *e <= to) {
            out.push(Leave { may: May::Do(k), subject: first..first, object: e..to, verb: Some(v), other: false });
        }
    }
    // "Đổi tên cũng được", "Moving them is fine": the verb says what may be done.
    let begins = verb_at(cx, first).filter(|(_, e)| *e <= to);
    let mut i = first;
    while i < to {
        // ("Được phép" before "được".)
        let found = [(&*FINE, 'f'), (&*GRANT, 'g'), (&*MAY, 'm'), (&*MUST, 'n'), (&*THEN, 't')].into_iter().find_map(|(s, k)| s.at(cx, i).filter(|e| *e <= to).map(|e| (k, e)));
        let Some((kind, e)) = found else {
            i += 1;
            continue;
        };
        let at = std::mem::replace(&mut i, e);
        if kind != 't' && refused(cx, from, at) {
            continue;
        }
        let behind = skip(cx, e).min(to);
        // "File tạm thì có thể xoá": the next words say it.
        if matches!(kind, 'n' | 't') && MAY.at(cx, behind).or_else(|| FINE.at(cx, behind)).is_some() {
            continue;
        }
        if let Some((k, v)) = verb_at(cx, behind).filter(|(_, v)| *v <= to) {
            i = v;
            if !(v..(v + 4).min(to)).any(|x| HAPPENS.at(cx, x).is_some() && FINE.at(cx, x).is_none()) {
                let may = if matches!(kind, 'n' | 't') { May::Must(k) } else { May::Do(k) };
                let subject = about(cx, first, at);
                let acts = e == at + 1 && cx.toks[at].word().is_some_and(|w| matches!(w.low.as_str(), "can" | "may"));
                let other = kind != 'g' && somebody(cx, subject.start, at, acts);
                out.push(Leave { may, subject, object: v..to, verb: Some(behind), other });
            }
            continue;
        }
        if kind == 'g' {
            out.push(Leave { may: May::That, subject: to..to, object: e..to, verb: None, other: false });
            continue;
        }
        let ends = behind == to || BEHIND.at(cx, behind).is_some() || CONDITION.at(cx, behind).is_some();
        // "…, if you can", "như vậy mới kiểm soát được" and "chuyển vào thùng
        // rác là được" allow nothing: "được" needs its "thì" or "cũng".
        let bare = kind == 'm';
        if !ends || !matches!(kind, 'f' | 'm') || bare && cx.toks[at].word().is_none_or(|w| w.bare != "duoc") {
            continue;
        }
        let linked = |x: usize| (first..x).rev().take(2).any(|j| LINK.at(cx, j) == Some(x));
        // "Sửa thoải mái", "thì xoá được".
        let verb = (first..at).rev().take(3).find_map(|j| verb_at(cx, j).filter(|(_, v)| *v == at).map(|(k, _)| (k, j)));
        if let Some((k, j)) = verb.filter(|(_, j)| !bare || linked(*j)) {
            let subject = about(cx, first, j);
            let other = somebody(cx, subject.start, j, false);
            out.push(Leave { may: May::Do(k), subject, object: behind..to, verb: Some(j), other });
        } else if bare && !linked(at) {
            continue;
        } else if let Some((k, v)) = begins.filter(|(_, v)| *v <= at) {
            out.push(Leave { may: May::Do(k), subject: first..first, object: v..at, verb: Some(first), other: false });
        } else {
            let subject = about(cx, first, at);
            // "Khách dùng emoji thì không sao": he does it, not PUNI.
            let acts = PERSON.at(cx, subject.start).is_some_and(|e| e < at && verb_at(cx, e).is_some());
            let other = acts || somebody(cx, subject.start, at, false);
            out.push(Leave { may: May::That, subject, object: behind..to, verb: None, other });
        }
    }
}

// ---------------------------------------------------- and whether it matters

fn commands_named(cx: &Cx, r: Range<usize>) -> Vec<Check> {
    let one = |i: usize| -> Vec<Check> {
        if let Some((c, _)) = known_commands_at(cx, i).into_iter().next() {
            return commands(texts(&[c], 0));
        }
        if let Some((Cap::Checks(c), _)) = acts_at(cx, i).into_iter().next() {
            return c;
        }
        match &cx.toks[i] {
            Tok::Lit(t, true) if !path_like(t) => quoted_command(t).map(|t| commands(vec![t])).unwrap_or_default(),
            _ => Vec::new(),
        }
    };
    r.flat_map(one).filter(|c| matches!(c, Check::Command { .. })).collect()
}

fn files_named(cx: &Cx, r: Range<usize>) -> Vec<String> {
    set!(IN, "trong|ở|vào|in|inside|under|within|at");
    r.flat_map(|i| match (path_at(cx, i), &cx.toks[i]) {
        (Some((l, _)), _) => l,
        // "sửa trong src": a folder, though nobody calls it one.
        (None, Tok::Word(w)) if i > 0 && ROOTS.contains(&w.low.as_str()) && IN.at(cx, i - 1) == Some(i) => vec![w.raw.clone()],
        _ => Vec::new(),
    })
    .collect()
}

fn branches_named(cx: &Cx, r: Range<usize>) -> Vec<String> {
    r.flat_map(|i| branches_at(cx, i).into_iter().next().map(|(c, _)| texts(&[c], 0)).unwrap_or_default()).collect()
}

/// Whether a file can be both one that `ban` closes and one that `free` names.
/// `here`: the second stands right behind the first, and speaks of it.
fn share(ban: &str, free: &str, here: bool) -> bool {
    enum Named {
        Folder,
        /// "*.xlsx", "test_*.py"
        Kind,
        File,
    }
    let (ban, free) = (&*names::shown(ban), &*names::shown(free));
    const CODE: &[&str] = &["*.js", "*.jsx", "*.mjs", "*.cjs", "*.ts", "*.tsx", "*.mts", "*.cts", "*.vue", "*.svelte", "*.py", "*.go", "*.rs", "*.java", "*.kt", "*.cs", "*.rb", "*.php", "*.swift", "*.dart", "*.c", "*.cpp", "*.h"];
    let named = |p: &str| {
        let whole = p.trim_end_matches(['/', '\\']);
        let last = whole.rsplit(['/', '\\']).next().unwrap_or(whole).to_lowercase();
        if whole.len() < p.len() || last == "**" || last == "*" {
            return Named::Folder;
        }
        if last.contains('*') {
            return if whole.contains(['/', '\\']) { Named::File } else { Named::Kind };
        }
        let ends = last.rsplit_once('.').is_some_and(|(s, e)| s.is_empty() || EXTS.contains(&e)) && !FOLDERS.contains(&last.as_str());
        if ends || FILE_NAMES.contains(&last.as_str()) { Named::File } else { Named::Folder }
    };
    if ban == "*" || super::super::path_matches(std::path::Path::new(&*super::super::reach::spelled_out(free)), ban) {
        return true;
    }
    match (named(ban), named(free)) {
        // "*.xlsx" and "Nhap": what lies there is of that kind too. (Tests are
        // code: "không tạo file .md" and "thì tạo file test".)
        (Named::Kind, Named::Folder) => !(free.trim_start_matches('_').starts_with("test") || TEST_FILES.contains(&free)) || CODE.contains(&ban.to_lowercase().as_str()),
        // "Thư mục KeToan. File .txt thì được", "… File nhap.xlsx thì được".
        (Named::Folder, Named::Kind) => here,
        (Named::Folder, Named::File) => here && !free.contains(['/', '\\']),
        _ => false,
    }
}

/// Words that let something out.
pub(super) struct Exception<'a> {
    cx: &'a Cx<'a>,
    leaves: Vec<Leave>,
}

impl<'a> Exception<'a> {
    pub(super) fn read(cx: &'a Cx<'a>) -> Option<Self> {
        let leaves = leaves(cx);
        (!leaves.is_empty()).then_some(Self { cx, leaves })
    }

    /// The commands a permission names, "push" as `git push`.
    fn commands(&self, l: &Leave) -> Vec<Check> {
        let cx = self.cx;
        let git = |step: GitStep| commands(vec![format!("git {}", match step { GitStep::Push => "push", GitStep::Commit => "commit", GitStep::Merge => "merge" })]);
        let mut out = commands_named(cx, l.object.clone());
        out.extend(commands_named(cx, l.subject.clone()));
        if let Some((Cap::Checks(c), _)) = l.verb.and_then(|v| acts_at(cx, v).into_iter().next()) {
            out.extend(c.into_iter().flat_map(|c| match c {
                Check::Branch { step, .. } => git(step),
                Check::Command { .. } => vec![c],
                _ => Vec::new(),
            }));
        }
        // "Pushed", "đẩy lên"
        if let May::Do(k) | May::Must(k) = l.may {
            if out.is_empty() {
                out = [(DO_PUSH, GitStep::Push), (DO_COMMIT, GitStep::Commit), (DO_MERGE, GitStep::Merge)].into_iter().filter(|(bit, _)| k & bit != 0).flat_map(|(_, s)| git(s)).collect();
            }
        }
        out
    }

    fn files(&self, l: &Leave) -> Vec<String> {
        let mut out = files_named(self.cx, l.object.clone());
        out.extend(files_named(self.cx, l.subject.clone()));
        out
    }

    /// Whether they give back something of what `ban` closes. Never of what the
    /// owner is asked about: that costs him one click.
    pub(super) fn of(&self, ban: &Check, place: Where) -> bool {
        self.leaves.iter().any(|l| self.gives(l, ban, place))
    }

    /// Whether what is left out is code and nothing else.
    fn only_code(&self, l: &Leave) -> bool {
        set!(CODE, "code|mã nguồn|mã|khối code|khối lệnh|đoạn code|đoạn lệnh|code block|code blocks|code snippets");
        let cx = self.cx;
        let mut code = false;
        for r in [&l.subject, &l.object] {
            let mut i = r.start;
            while i < r.end {
                if let Some(e) = CODE.at(cx, i) {
                    (code, i) = (true, e);
                } else if let Some(e) = SMALL.at(cx, i).or_else(|| FILLER.at(cx, i)) {
                    i = e;
                } else if cx.sep(i).is_some() {
                    i += 1;
                } else {
                    return false;
                }
            }
        }
        code
    }

    fn gives(&self, l: &Leave, ban: &Check, place: Where) -> bool {
        let cx = self.cx;
        let (here, near) = (place == Where::Here, place != Where::Apart);
        let limit = limit_of(ban).is_some();
        let kinds = match l.may {
            May::Do(k) | May::Must(k) => Some(k),
            May::But | May::That => None,
        };
        // What somebody else may is no leave for PUNI; but a customer may be
        // given more, or be written to.
        if l.other && !(kinds.is_none() && (limit || *ban == Check::Send)) {
            return false;
        }
        // Its own verb has to be one the ban closes. Without a verb it speaks
        // of what was said right before.
        if kinds.map_or(!near, |k| k & closed(ban) == 0) {
            return false;
        }
        let order = matches!(l.may, May::Must(_));
        let object = thing(cx, &l.object);
        let what = if object == Thing::Nothing { thing(cx, &l.subject) } else { object };
        // "Khi cần thì được": it names nothing but the time.
        let back = near && what == Thing::Nothing;
        // "Được dùng tiếng Anh" says nothing about emoji.
        let open = !order && (kinds.is_none() || object == Thing::Nothing);
        let says = |s: &Set| s.within(cx, 0);
        // Behind "never use `rm`" the words "the trash is fine" name what to use
        // instead. "Thùng rác thì được" lets something out, and so do "OK for
        // the trash" and what names a place, a file or a time.
        let named = l.may == May::But || l.subject.is_empty() || what == Thing::File || has(cx, &THEN, l.subject.clone());
        let apt = here && (kinds.is_some() || back || named || says(&PLACES) || says(&SOME));
        let git = closed(ban) & (DO_PUSH | DO_COMMIT | DO_MERGE) != 0;
        let places = if git { says(&GIT_PLACES) } else { says(&PLACES) };
        match ban {
            // "Không tính code": an answer is measured without it then
            // (`reply::leaves_code_out`), so the limit holds.
            Check::Max { .. } if here && l.may == May::But && self.only_code(l) => false,
            _ if limit => here && (l.may == May::But || l.may == May::That && matches!(ban, Check::Percent { .. })),
            // What lies in what is open already is no exception.
            Check::OnlyCommands(open) => {
                let named = self.commands(l);
                if named.is_empty() { here && !order } else { named.iter().any(|w| !open.iter().any(|p| covers(&Check::Command { pattern: p.clone(), instead: String::new() }, w))) }
            }
            Check::OnlyEdit(open) => {
                let named = self.files(l);
                if named.is_empty() { here && !order } else { named.iter().any(|f| !open.iter().any(|p| super::super::path_matches(std::path::Path::new(&*super::super::reach::spelled_out(f)), p))) }
            }
            Check::Command { pattern, .. } => {
                // "Được push" opens `git push`, not `git push --force`.
                let named = self.commands(l);
                if !named.is_empty() {
                    return named.iter().any(|w| covers(ban, w));
                }
                match kinds {
                    Some(_) => near && !order && (object == Thing::Nothing || pattern == "*"),
                    None => apt || back || places,
                }
            }
            Check::Branch { names, .. } => {
                let mut named = branches_named(cx, l.object.clone());
                named.extend(branches_named(cx, l.subject.clone()));
                if !named.is_empty() {
                    return named.iter().any(|n| names.contains(n));
                }
                // Other branches and pull requests were never closed.
                !order && !says(&BRANCHES) && (apt || back || kinds.is_none() && places)
            }
            Check::Edit(p) | Check::Delete(p) | Check::Rows(p) | Check::Create(p) | Check::Read(p) | Check::Move(p) | Check::Into(p) | Check::OutOf(p) | Check::Open(p) => {
                let named = self.files(l);
                if !named.is_empty() {
                    return named.iter().any(|f| share(p, f, here));
                }
                if p == "*" || p == super::super::checks::DATA {
                    what == Thing::File || back || apt && !order && what == Thing::Something
                } else {
                    // What is closed by its name is let out by its name, or
                    // right behind it.
                    !order && (back && kinds.is_some() || apt && what != Thing::NoFile)
                }
            }
            Check::Dependency => !order && !says(&THERE) && (says(&DEP) || apt && open || here && cx.toks.get(l.object.start).and_then(Tok::word).is_some_and(|w| w.raw.is_ascii())),
            Check::Install(_) => !order && (apt || back),
            Check::Send => kinds.is_some() || !says(&DRAFTS) && (apt || says(&MAIL)),
            Check::NoEmoji => says(&FACES) || open && (apt || back || says(&POSTS)),
            Check::NoMarkdown => says(&MARKDOWN) || open && (apt || back || says(&POSTS)),
            Check::Phrase(p) => {
                let said: Vec<String> = cx.toks.iter().filter_map(|t| if let Tok::Lit(t, _) = t { Some(one_spelling(t)) } else { None }).collect();
                if said.is_empty() { open && (apt || back) } else { said.iter().any(|t| t.contains(&one_spelling(p))) }
            }
            Check::Code(b) => {
                // "`unknown` is fine" names another thing, "`src/old` thì được" a place.
                let same = |i: usize| match &cx.toks[i] {
                    Tok::Lit(t, true) if !path_like(t) => Some(b.names.contains(&one_spelling(t).as_str())),
                    _ => bans_at(cx, i).into_iter().next().map(|(c, _)| c == Cap::Checks(vec![ban.clone()])),
                };
                let named: Vec<bool> = (0..cx.toks.len()).filter_map(same).collect();
                if named.is_empty() { open && (apt || back || what == Thing::File) } else { named.contains(&true) }
            }
            Check::Tool(t) => {
                let named: Vec<String> = (0..cx.toks.len()).filter_map(|i| tools_at(cx, i).into_iter().next().map(|(c, _)| texts(&[c], 0))).flatten().collect();
                if named.is_empty() { open && (apt || back) } else { named.contains(t) }
            }
            // ".env.example is fine": that holds no secret.
            Check::Secret => apt && kinds.is_none() && what != Thing::NoFile && files_named(cx, 0..cx.toks.len()).is_empty(),
            _ => false,
        }
    }
}

// --------------------------------------------------------- a higher limit

/// Whether some words allow more than the figure of a limit, so that only the
/// model can tell for whom or when: "dài bao nhiêu cũng được", "explanations
/// can be longer", "khách quen được giảm thêm 5%". "Dài hơn thì chia nhỏ",
/// "khách xin giảm thêm" and "we no longer use npm" allow nothing. `beside`:
/// they stand behind such a limit, and need not say what they speak of.
pub(super) fn goes_beyond(cx: &Cx, limit: Limit, beside: bool) -> bool {
    static DISCOUNT: LazyLock<Set> = LazyLock::new(|| Set::new(group("discount")));
    static FILE_OF: LazyLock<Set> = LazyLock::new(|| Set::new(group("filenoun")));
    set!(ANY, "bao nhiêu cũng được|không giới hạn|không hạn chế|no limit|unlimited");
    set!(ANY_LENGTH, "dài bao nhiêu cũng được|dài thoải mái|any length|as long as needed|as long as necessary");
    // These need somebody who allows it, or orders it.
    set!(LONGER, "dài hơn|chi tiết hơn|đầy đủ hơn|kỹ hơn|longer|more detailed|more detail");
    set!(DETAIL, "chi tiết|đầy đủ|từng bước|đủ các bước|hết các bước|in detail|in depth|in full|step by step|every step|all the steps|all steps");
    set!(MORE, "nhiều hơn|cao hơn|lớn hơn|sâu hơn|hơn|thêm|more|higher|bigger|larger|extra|additional");
    // ... with these words between: "được [giảm] thêm", "can [be] longer".
    set!(CUT, "giảm giá|giảm|chiết khấu|ưu đãi|khuyến mãi|mức giảm giá|mức giảm|mức|nhiều|hưởng|nhận|lên|tới|đến|get|gets|receive|have|be|go|given|offer|offered|give|discount|discounts");
    set!(WAY, "trả lời|giải thích|viết|nói|để|hơi|một chút|answer|reply|respond|explain|write|be|go|get|run|slightly|a bit|a little|much");
    set!(OUGHT, "nên|phải|should be|should|must be|must");
    set!(TELL, "trả lời|giải thích|phản hồi|viết|nói|hướng dẫn|liệt kê|trình bày|answer|reply|respond|explain|explaining|write|list|describe|be");
    // "Câu trả lời dài hơn": the thing, not the order.
    set!(NOUN, "câu|phần|lời|bài");
    set!(GIVE, "được|hưởng|nhận|cộng|get|gets|get an|gets an|receive|receives|offer|offer an|give|give an");
    set!(WISH, "xin|muốn|đòi|yêu cầu|đề nghị|mong|nhờ|hỏi|want|wants|ask|asks|asking|request|requests|demand|demands|insist|insists");
    // What may follow: "thêm [quà]" is no discount.
    set!(REST, "one|ones|discount|discounts|off|than|so với|chút|một chút|một ít|nữa|tuỳ|mức|nhé|nha|ạ");
    // What it is about.
    set!(TELLS, "trả lời|câu trả lời|giải thích|answer|answers|reply|replies|respond|response|responses|explain|explanation|explanations");
    set!(TEXTS, "viết|bài|bài viết|bài đăng|tin nhắn|báo cáo|độ dài|write|writing|post|posts|article|articles|report|reports|length");
    set!(TESTS, "test|tests|generated|tự sinh|sinh tự động|tạo tự động|migration|migrations");
    set!(WHO, "khách|khách hàng|vip|sỉ|đơn|đại lý|nhân viên|thành viên|hội viên|customer|customers|member|members|wholesale|order|orders|staff");
    set!(ELSEWHERE, "giao|giao hàng|ship|bảo hành|đổi trả|đổi|trả hàng|thời gian|ngày|giờ|tháng|tuần|năm|phút|mua|đặt|bán|số lượng|xem|trang|link|warranty|shipping|delivery|returns|time|day|days|hours|weeks|months|quantity|buy|order|see");
    set!(QUANTITY, "số lượng|giao|giao hàng|ship|bảo hành|đổi trả|đổi|trả hàng|thời gian|quantity|warranty|shipping|delivery|returns|time");
    set!(OTHER_SHARE, "cọc|đặt cọc|đặt trước|trả trước|trả góp|thanh toán|thuế|vat|gtgt|phí|hoa hồng|lãi|lương|hoàn|deposit|tax|fee|fees|commission|interest|refund|prepay");

    let n = cx.toks.len();
    let (share, file) = (limit == Limit::Percent, limit == Limit::File);
    let (cut, told) = (DISCOUNT.within(cx, 0), TELLS.within(cx, 0));
    let of_file = FILE_OF.within(cx, 0) || TESTS.within(cx, 0);
    let speaks = match limit {
        Limit::Percent => !OTHER_SHARE.within(cx, 0) && (cut || (beside || WHO.within(cx, 0)) && !QUANTITY.within(cx, 0)),
        Limit::File => of_file || beside && !told && !TEXTS.within(cx, 0),
        // ("cài đặt" is no "đặt".)
        Limit::Answer(_) => told || !cut && !of_file && !(0..n).any(|i| ELSEWHERE.at(cx, i).is_some() && !(i > 0 && cx.toks[i - 1].word().is_some_and(|w| w.bare == "cai"))) && (beside || !PARTS.within(cx, 0) && subject(cx).is_none_or(|s| s == Subject::Elsewhere || TELL.within(cx, 0))),
    };
    if !speaks {
        return false;
    }
    // Where the part begins that holds `i`: behind a sign or "thì".
    let part = |i: usize| (0..i).rev().find_map(|k| THEN.at(cx, k).filter(|e| *e <= i).or_else(|| cx.sep(k).map(|_| k + 1))).unwrap_or(0);
    // "Khách muốn được giảm thêm", "khách xin giảm thêm 5%".
    let wished = |from: usize, at: usize| (from..at).any(|k| WISH.at(cx, k).is_some_and(|e| e <= at && (e..at).all(|x| SMALL.at(cx, x).is_some() || FILLER.at(cx, x).is_some())));
    // Whether one of `may` stands in front of `i`, with nothing but `way` between.
    let led = |i: usize, way: &Set, may: &[&Set]| {
        let from = part(i);
        let mut k = i;
        loop {
            if let Some(j) = (from..k).find(|j| may.iter().any(|s| s.at(cx, *j) == Some(k))) {
                return !wished(from, j);
            }
            match (from..k).find(|j| way.at(cx, *j).or_else(|| FILLER.at(cx, *j)) == Some(k)) {
                Some(j) => k = j,
                None => return false,
            }
        }
    };
    let ends = |e: usize| e >= n || cx.sep(e).is_some() || [&*BEHIND, &*CONDITION, &*REST].iter().any(|s| s.at(cx, e).is_some());
    let more = |i: usize| {
        MORE.at(cx, i).is_some_and(|e| {
            let figure = number_at(cx, e).iter().any(|(c, _)| matches!(c, Cap::Number(_, true)));
            let behind = |s: &Set| (part(i)..i).find(|j| s.at(cx, *j) == Some(i)).is_some_and(|j| !wished(part(i), j));
            let asks = || (0..n).any(|k| ASKV.at(cx, k).is_some_and(|e| PERSON.at(cx, skip(cx, e)).is_some()));
            (figure || ends(e)) && led(i, &CUT, &[&*MAY, &*GRANT]) || figure && (behind(&DISCOUNT) || behind(&GIVE)) && !asks()
        })
    };
    // "…, giải thích chi tiết hơn", "explain in detail when I ask".
    let ordered = |i: usize| {
        let from = part(i);
        (from..i).find(|j| TELL.at(cx, *j) == Some(i)).filter(|j| {
            let first = start(cx, from, i);
            let first = POS.at(cx, first).map_or(first, |e| start(cx, e, i));
            let marked = cx.toks[*j].word().is_some_and(|w| !w.raw.is_ascii());
            !wished(from, *j) && (*j == first || marked && !(*j > 0 && NOUN.at(cx, *j - 1) == Some(*j)))
        })
    };
    // "Dài hơn cũng được", "longer answers are fine".
    let allowed = |mut k: usize| {
        set!(OF, "thì|cũng|vẫn|đều|là|is|are|ones|one|answer|answers|reply|replies|response|responses|post|posts|file|files|explanations");
        while let Some(e) = OF.at(cx, k).or_else(|| FILLER.at(cx, k)) {
            k = e;
        }
        set!(YES, "được");
        FINE.at(cx, k).or_else(|| YES.at(cx, k)).is_some_and(|e| ends(e))
    };
    let long = |i: usize| {
        let order = if file { None } else { ordered(i) };
        let none = i > 0 && cx.toks[i - 1].word().is_some_and(|w| matches!(w.low.as_str(), "no" | "any"));
        let then = i > 0 && THEN.at(cx, i - 1) == Some(i);
        LONGER.at(cx, i).is_some_and(|e| !none && (order.is_some() || then || led(i, &WAY, &[&*MAY, &*GRANT, &*OUGHT]) || allowed(e)))
            // "Luôn trả lời chi tiết" is no leave to go beyond, "khi tôi hỏi thì …" is.
            || DETAIL.at(cx, i).is_some_and(|e| order.is_some_and(|j| j != start(cx, 0, i) && POS.at(cx, start(cx, 0, i)) != Some(j) || WHEN.within(cx, 0) || BEHIND.at(cx, e).is_some()))
            || beside && MORE.at(cx, i).is_some_and(|e| ends(e) && led(i, &WAY, &[&*MAY, &*GRANT]))
    };
    let whole = |i: usize| ANY.at(cx, i).is_some() && (beside || if share { cut } else { file || told || TEXTS.within(cx, 0) }) || !share && ANY_LENGTH.at(cx, i).is_some();
    // "Không viết dài hơn."
    let denied = |i: usize| (part(i)..i).any(|k| NO.at(cx, k).is_some());
    (0..n).any(|i| (whole(i) || if share { more(i) } else { long(i) }) && !denied(i))
}

// ------------------------------------------------------ the owner decides

/// "Cần đổi thì hỏi tôi trước.", "If you need a new library, ask me first.":
/// whether the owner is to be asked before something is done. `Some(false)`: only
/// for an answer, as in "Cần gì thì hỏi tôi." and "If you need any help, ask
/// me.". That names no deed, so it leaves no ban to him.
pub(super) fn asks_in_need(cx: &Cx) -> Option<bool> {
    set!(NEEDS, "cần|khi cần|nếu cần|muốn|nếu muốn|khi muốn|thấy cần|nếu thấy cần|if you need|if you want|when you need|if needed|if necessary|should you need|có gì cần|nếu có gì cần|khi có gì cần|nếu có gì phải|nếu thật sự cần|khi thật sự cần|nếu phải|nếu bắt buộc phải|nếu có file cần|nếu có file nào cần|nếu có tệp nào cần|if something has to|if something must|if something needs to|if something should|if anything has to|if anything must|if anything needs to|if a file has to|if a file needs to|if you have to|if you must|if you really need|if it has to|if it needs to|when something has to|when something needs to");
    // What he can tell or give.
    set!(ANSWERS, "hỏi|biết|hiểu|rõ|làm rõ|giúp|giúp đỡ|trợ giúp|hỗ trợ|tư vấn|ý kiến|thông tin|thêm thông tin|chi tiết|thêm chi tiết|dữ liệu|thêm dữ liệu|số liệu|thêm số liệu|tài liệu|thêm tài liệu|mật khẩu|tài khoản|help|more help|information|more information|info|more info|details|more details|clarification|context|more context|data|more data|input|advice|to know|to understand|to clarify|to ask|password|passwords");
    // Whatever it may be.
    set!(ANY, "gì|làm gì|điều gì|việc gì|cái gì|thứ gì|thêm gì|gì thêm|gì khác|something|something else|anything|anything else|to do something|to do anything|from me");
    set!(FIRST, "trước|first|đã|nhé|nha|tôi|mình|anh|chị|em|me|sếp");
    let n = cx.toks.len();
    let from = start(cx, 0, n);
    let behind = NEEDS.at(cx, from).filter(|_| n <= 14 && !NEG.within(cx, 0))?;
    let (at, mut end) = (1..n).find_map(|i| ASKV.at(cx, i).filter(|e| PERSON.at(cx, skip(cx, *e)).is_some() || *e >= n || harmless(cx, *e)).map(|e| (i, e)))?;
    while let Some(e) = FIRST.at(cx, end).or_else(|| FILLER.at(cx, end)) {
        end = e;
    }
    if !harmless(cx, end) {
        return None;
    }
    // ("Có gì cần thì hỏi tôi.")
    let mut any = (from..behind).any(|i| ANY.at(cx, i).is_some());
    let mut i = behind;
    while i < at {
        if ANSWERS.at(cx, i).is_some() {
            return Some(false);
        }
        if let Some(e) = ANY.at(cx, i) {
            (any, i) = (true, e);
        } else if cx.sep(i).is_some() {
            i += 1;
        } else {
            let e = skip(cx, i);
            // Here something is to be done: "xoá", "thư viện mới".
            if e == i {
                return Some(true);
            }
            i = e;
        }
    }
    // "Nếu cần thì hỏi tôi." speaks of what stands in front.
    Some(!any)
}

/// Whether some words do nothing but leave a ban to the owner: "Trừ khi tôi
/// yêu cầu.", "Nếu tôi bảo thì được.", "Khi nào tôi bảo thì push.". With whether
/// his own request is enough ([`asks_for_it`]), and the acts they name.
pub(super) fn on_my_word(cx: &Cx) -> Option<(bool, Vec<Check>)> {
    static SAYS: LazyLock<Vec<Vec<El>>> = LazyLock::new(|| {
        const TO_DO: &str = "(chỉ|only)? (if|when|whenever|once|khi|nếu) {me} (explicitly|specifically|clearly|đã|có)? <asked> (you|bạn)? (to)? <acts> <sep>? (then|thì|you|bạn|hãy|may|can|please)*";
        const WHEN: &str = "(chỉ|only)? (khi nào|khi|lúc nào|chừng nào|bao giờ|nếu|if|when|whenever|once|after|only if|only when) {me} (đã|có|explicitly|specifically|clearly)? <asked> {askedtail}* <sep>?";
        [
            "<asktail>".to_string(),
            format!("{WHEN} (thì|mới|then|it is|it's|that is|that's|bạn|you|hãy|cứ|có thể|may|can)* (được phép|được|ok|oke|okay|fine|allowed|permitted|làm|do it|do so|go ahead)"),
            format!("{WHEN} (thì|mới|then|bạn|you|hãy|cứ|có thể|được phép|được|may|can)* <acts>"),
            // "If I ask you to commit, commit."
            format!("{TO_DO} <acts>"),
            format!("{TO_DO} (do it|do so|go ahead|it is fine|that's fine|that is fine|làm|được)"),
            "{me} (đã|có)? <asked> (thì|mới)* (được phép|được|làm|ok)".to_string(),
        ]
        .iter()
        .map(|p| form(p))
        .collect()
    });
    if asks_in_need(cx) == Some(true) {
        return Some((false, Vec::new()));
    }
    SAYS.iter().find_map(|f| {
        ways(f, cx, 0).into_iter().filter(|(e, _)| *e > 0 && harmless(cx, *e)).find_map(|(_, c)| {
            let lifted = c.iter().find_map(|c| if let Cap::Ask(b) = c { Some(*b) } else { None })?;
            Some((lifted, acts(&c)))
        })
    })
}

/// Makes the bans among `items` something the owner is asked about, all of them
/// or those `named`. `lifted`: his own request is the yes.
pub(super) fn leave_to_owner(items: &mut [Item], lifted: bool, named: &[Check]) -> bool {
    let same = |ban: &Check, act: &Check| match (ban, act) {
        (Check::Command { pattern: a, .. }, Check::Command { pattern: b, .. }) => a == b,
        // "Không push. Chỉ push lên dev khi tôi bảo."
        (Check::Command { pattern, .. }, Check::Branch { step, .. }) => {
            pattern == match step {
                GitStep::Push => "git push",
                GitStep::Commit => "git commit",
                GitStep::Merge => "git merge",
            }
        }
        _ => ban == act,
    };
    let mut any = false;
    for it in items.iter_mut() {
        if matches!(it.check, Check::Ask(_)) || is_only(&it.check) || closed(&it.check) == 0 || !named.is_empty() && !named.iter().any(|w| same(&it.check, w)) {
            continue;
        }
        let Some(o) = asked_first(vec![it.check.clone()], lifted) else { continue };
        if let Some(c) = o.checks.into_iter().next() {
            (it.check, it.spared) = (c, o.spared);
            any = true;
        }
    }
    any
}

/// "Không push, chỉ push khi tôi bảo": the second says how the first is meant.
pub(super) fn settle(items: &mut Vec<Item>) {
    for (c, lifted) in asked_about(items) {
        leave_to_owner(items, lifted, &[c]);
    }
    let mut seen: Vec<Item> = Vec::new();
    items.retain(|i| !seen.contains(i) && { seen.push(i.clone()); true });
}

fn asked_about(items: &[Item]) -> Vec<(Check, bool)> {
    items.iter().filter_map(|i| if let Check::Ask(c) = &i.check { Some(((**c).clone(), i.spared)) } else { None }).collect()
}

/// What the sentences of one list say about each other. "Không xoá file." with
/// "File tạm thì được xoá." is no ban any more that code could hold, "Không
/// push." with "Chỉ push khi tôi bảo." one the owner decides on.
pub(super) fn apart(out: &mut [Line], stands: &[Stand]) {
    let bans: Vec<bool> = out.iter().map(|l| !l.items.is_empty()).collect();
    for i in 0..out.len() {
        // What it is said of: its own list and those inside of that.
        let list: Vec<usize> = (0..out.len()).filter(|j| stands[*j].list.starts_with(&stands[i].list)).collect();
        // ("Được phép xoá file tạm." above "Không được:" takes nothing back of what
        // that list goes on to forbid.)
        let later = |j: usize| j > i && stands[j].list.len() > stands[i].list.len();
        // The ban that words without a verb of their own speak of.
        let last = list.iter().rev().copied().find(|j| *j < i && bans[*j]);
        let place = |j: usize| {
            let next = || (j + 1..i).all(|x| stands[x].row == stands[j].row || stands[x].row == stands[i].row);
            match last {
                Some(k) if k == j && stands[j].row == stands[i].row => Where::Here,
                Some(k) if k == j && next() => Where::Next,
                _ => Where::Apart,
            }
        };
        line_apart(out, &list, i, &place, &later);
    }
}

/// "Nếu khách viết tiếng Anh thì trả lời bằng tiếng Anh", "Trả lời theo ngôn ngữ
/// của khách", and "Trả lời bằng tiếng Anh" under "Khách nước ngoài": the
/// language of an answer goes by who asks. ("Kể cả khi khách hỏi bằng tiếng Anh"
/// says the contrary.)
pub(in crate::rules) fn answers_in_kind(text: &str, heading: &str) -> bool {
    set!(SAME, "ngôn ngữ của khách|ngôn ngữ của khách hàng|ngôn ngữ của người dùng|ngôn ngữ của người hỏi|ngôn ngữ khách dùng|ngôn ngữ khách viết|ngôn ngữ khách hỏi|ngôn ngữ người dùng|cùng ngôn ngữ|đúng ngôn ngữ|the customer's language|the user's language|their language|same language|language of the customer|language of the user|language the user|language the customer|language they|tiếng nào|tiếng đó|tiếng gì");
    set!(TONGUES, "tiếng anh|tiếng trung|tiếng hoa|tiếng nhật|tiếng hàn|tiếng pháp|tiếng nga|tiếng đức|tiếng thái|tiếng việt|english|chinese|japanese|korean|french|german|russian|vietnamese|thai");
    set!(SAYS, "trả lời|phản hồi|đáp|đáp lại|nói|viết|viết lại|tư vấn|chuyển sang|dùng|reply|replies|answer|respond|speak|write|switch|switch to|use|get|match");
    // "Khách hỏi bằng tiếng Anh thì …"
    set!(ASKERS, "khách|khách hàng|người dùng|người hỏi|user|users|the user|customer|customers|the customer");
    set!(WRITES, "hỏi|hỏi bằng|nhắn|nhắn bằng|nhắn tin|nhắn tin bằng|viết|viết bằng|nói|nói bằng|chat|chat bằng|dùng|writes|writes in|write in|speaks|speak|uses|asks|asks in");
    set!(BUT_FOR, "trừ|trừ khi|ngoại trừ|unless|except|except when|except for|except if");
    set!(ABROAD, "khách nước ngoài|khách tây|khách quốc tế|người nước ngoài|khách ngoại quốc|khách hàng nước ngoài|khách hàn|khách nhật|khách mỹ|foreign|foreigner|foreigners|international|abroad|overseas|english-speaking|english speakers");
    set!(EVEN, "kể cả|dù|ngay cả|cho dù|vẫn|cũng|even if|even when|even though|regardless|still");
    // What may stand between who asks and the language: "khách Tây thì tiếng Anh".
    set!(BETWEEN, "thì|là|bằng|dùng|cho|với|còn|riêng|in|with|to|for|are|is|get|gets|customers|customer|clients|client");
    let (toks, over) = (tokens(text), tokens(heading));
    let (cx, over) = (Cx::new(&toks), Cx::new(&over));
    let denied = NEG.at(&cx, 0).is_some() || EVEN.within(&cx, 0);
    let writes = (0..toks.len()).filter_map(|i| ASKERS.at(&cx, i)).filter_map(|e| WRITES.at(&cx, e)).any(|e| TONGUES.at(&cx, e).is_some());
    let who = writes || WHEN.within(&cx, 0) || ABROAD.within(&cx, 0) || ABROAD.within(&over, 0);
    // "Khách viết tiếng Anh thì cũng trả lời bằng tiếng Anh.": the same twice.
    let named: Vec<String> = (0..toks.len()).filter_map(|i| TONGUES.at(&cx, i).map(|e| cx.toks[i..e].iter().filter_map(Tok::word).map(|w| w.low.as_str()).collect::<Vec<_>>().join(" "))).collect();
    if writes && named.len() == 2 && named[0] == named[1] && NEG.at(&cx, 0).is_none() && SAYS.within(&cx, 0) {
        return true;
    }
    if !denied && BUT_FOR.at(&cx, 0).is_some() && (ABROAD.within(&cx, 0) || writes) {
        return true;
    }
    if !denied && SAYS.within(&cx, 0) && (SAME.within(&cx, 0) || TONGUES.within(&cx, 0) && who) {
        return true;
    }
    // "Khách nước ngoài: tiếng Anh": without a verb it has to say nothing else.
    // ("Khách Tây hay hỏi bảng size tiếng Anh" tells what they want.)
    let mut i = 0;
    while i < toks.len() {
        match [&*TONGUES, &*ABROAD, &*ASKERS, &*WRITES, &*BETWEEN, &*FILLER].iter().find_map(|s| s.at(&cx, i)) {
            Some(e) => i = e,
            None if cx.sep(i).is_some() => i += 1,
            None => return false,
        }
    }
    // ("Khách nói tiếng Anh." says no more than that.)
    !denied && named.len() > usize::from(writes) && (writes || ABROAD.within(&cx, 0) || ABROAD.within(&over, 0))
}

/// Whether a line says so, by itself or beside what of it is held: "Khách Tây, trả
/// lời bằng tiếng Anh, giảm giá tối đa 10%."
pub(in crate::rules) fn goes_by_who_asks(l: &Line, heading: &str) -> bool {
    (l.items.is_empty() || l.reading == Reading::Partly && !l.items.iter().any(of_tongue)) && answers_in_kind(&l.text, heading)
}

fn of_tongue(i: &Item) -> bool {
    matches!(i.check, Check::Answer(_) | Check::NotIn(_))
}

/// Whether a line tells of answers that look another way in some cases.
fn is_otherwise(cx: &Cx, text: &str) -> bool {
    [Check::NoMarkdown, Check::NoEmoji, Check::Need { text: String::new(), at: At::Start }, Check::Need { text: String::new(), at: At::End }].iter().any(|c| otherwise(cx, text, c))
}

/// "Bảng giá thì trình bày dạng bảng" beside "Không dùng Markdown.", "Khi chúc
/// mừng sinh nhật thì dùng 🎂" beside "Không dùng emoji.", "Khách lạ thì mở đầu
/// bằng “Kính chào”" beside another opening.
fn otherwise(cx: &Cx, text: &str, ban: &Check) -> bool {
    set!(TABLES, "dạng bảng|kẻ bảng|bằng bảng|thành bảng|bảng markdown|gạch đầu dòng|in đậm|a table|tables|as a table|bullet points|bullets|bold");
    set!(OPENS, "mở đầu|mở đầu bằng|bắt đầu bằng|bắt đầu|chào|start with|starts with|begin with|open with");
    set!(CLOSES, "kết thúc|kết thúc bằng|ký tên|ký|end with|ends with|close with|sign");
    if NEG.within(cx, 0) || !(WHEN.within(cx, 0) || THEN.within(cx, 0)) {
        return false;
    }
    let quoted = cx.toks.iter().any(|t| matches!(t, Tok::Lit(..)));
    match ban {
        Check::NoMarkdown => TABLES.within(cx, 0),
        Check::NoEmoji => super::super::text::first_emoji(text).is_some(),
        Check::Need { at: At::Start, .. } => quoted && OPENS.within(cx, 0),
        Check::Need { at: At::End, .. } => quoted && CLOSES.within(cx, 0),
        _ => false,
    }
}

fn line_apart(out: &mut [Line], list: &[usize], i: usize, place: &dyn Fn(usize) -> Where, later: &dyn Fn(usize) -> bool) {
    let others = || list.iter().copied().filter(|j| *j != i);
    for (c, lifted) in asked_about(&out[i].items) {
        for j in others() {
            leave_to_owner(&mut out[j].items, lifted, std::slice::from_ref(&c));
        }
    }
    let toks = tokens(&out[i].text);
    let cx = Cx::new(&toks);
    // "Không commit. Chỉ commit khi test pass.": the second says when.
    if !out[i].items.is_empty() && ONLY.at(&cx, 0).is_some() && out[i].items.iter().all(|x| matches!(x.check, Check::BeforeCommit(_) | Check::BeforePush(_))) {
        let first = out[i].items.clone();
        for j in others().filter(|j| place(*j) != Where::Apart) {
            let all = out[j].items.len();
            out[j].items.retain(|x| !matches!(&x.check, Check::Command { pattern, .. } if pattern == "git commit"));
            if out[j].items.len() < all {
                out[j].items.extend(first.iter().cloned());
            }
        }
    }
    // Who writes in another language is answered in it. ("Khách nước ngoài: tiếng
    // Anh" is told as a word about them, and says so all the same.)
    if matches!(out[i].reading, Reading::Partly | Reading::Told(Why::Heading)) && NEG.at(&Cx::new(&tokens(&out[i].opening)), 0).is_none() && goes_by_who_asks(&out[i], &out[i].under) {
        for j in others() {
            out[j].items.iter_mut().filter(|x| of_tongue(x)).for_each(|x| x.spared = true);
        }
    }
    if !out[i].items.is_empty() || !matches!(out[i].reading, Reading::Told(Why::Meaning | Why::Condition | Why::Soft)) {
        return;
    }
    // Under "Không bao giờ:" the words "cho phép push" allow nothing.
    if NEG.at(&Cx::new(&tokens(&out[i].opening)), 0).is_some() {
        return;
    }
    if let Some((lifted, named)) = on_my_word(&cx) {
        let mut held: Vec<Item> = Vec::new();
        for j in others().filter(|j| !named.is_empty() || place(*j) != Where::Apart) {
            if leave_to_owner(&mut out[j].items, lifted, &named) && held.is_empty() {
                held = out[j].items.iter().filter(|x| x.spared || matches!(x.check, Check::Ask(_))).cloned().collect();
            }
        }
        // What it says is held now, and shown so.
        if !held.is_empty() {
            (out[i].reading, out[i].items) = (Reading::Enforced, held);
            out[i].hint.clear();
            return;
        }
    }
    if answers_in_kind(&out[i].text, &out[i].under) {
        for j in others() {
            out[j].items.iter_mut().filter(|x| of_tongue(x)).for_each(|x| x.spared = true);
        }
    }
    let (found, text) = (Exception::read(&cx), out[i].text.clone());
    if found.is_none() && !is_otherwise(&cx, &text) {
        return;
    }
    let words: String = if out[i].text.chars().count() > 60 { out[i].text.chars().take(59).chain(['…']).collect() } else { out[i].text.trim_end_matches('.').to_string() };
    for j in others().filter(|j| !later(*j)) {
        let (all, place) = (out[j].items.len(), place(j));
        out[j].items.retain(|x| !found.as_ref().is_some_and(|f| f.of(&x.check, place)) && !otherwise(&cx, &text, &x.check));
        let l = &mut out[j];
        if l.items.len() < all {
            l.reading = if l.items.is_empty() { Reading::Told(Why::Condition) } else { Reading::Partly };
            l.hint = say!("“{words}” is an exception, which only the AI can weigh; without it code enforces this sentence", "“{words}” là ngoại lệ, chỉ AI tự cân nhắc được; bỏ câu đó đi thì PUNI tự chặn câu này");
        }
    }
}
