//! Learning without being told to: looking through a chat for what the user
//! said about themself and how they want things ([`review`]), and Dream, which
//! works the journal of past conversations into memory ([`run_dream`]).
//!
//! The model proposes operations, code decides what becomes of them. No call is
//! made unless the user said something that could be worth keeping
//! ([`signal`]); what comes from a chat needs the user's own words as proof, so
//! nothing a tool, a page or the assistant said can get in; every change is
//! announced in the chat and can be taken back. An answer that was cut off
//! changes nothing, and the journal counts as read only as far as it was
//! really worked in. The quote as proof is an idea of oh-my-pi's
//! (`sharpshooter/extract.ts`, MIT), what to keep and what not is close to
//! hermes-agent's review prompt (MIT).

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use super::guard::compose;
use super::notes::{clip, fold, Change};
use super::{both_ends, ops_from, usage, Action, HistoryEntry, MemoryStore, Op, Outcome, Refused, Target, SHOWN};
use crate::config::{resolve_model_runtime, utility_runtime, Config, ResolvedModelRuntime};
use crate::db::Said;
use crate::events::{chat_id_from_key, LOCAL_SESSION_PREFIX};
use crate::state::AppState;
use crate::tools::repair::{parse_loosely, Parsed};
use crate::utility::ask;

const MINUTE: i64 = 60_000;
/// A chat is looked through at most this often.
const REVIEW_EVERY: i64 = 20 * MINUTE;
/// … once nobody has said anything for this long …
const QUIET_AFTER: i64 = 3 * MINUTE;
/// … and not when that was longer ago than this (when PUNI was closed in between).
const LOOK_BACK: i64 = 24 * 60 * MINUTE;
/// Characters of a chat that are looked at in one go.
const REVIEW_CHARS: usize = 12_000;
const REVIEW_CHANGES: usize = 5;
/// Session metadata: `{"upto_ms": newest message looked at, "at_ms": when, "fails": how often no answer came}`.
const REVIEW_KEY: &str = "memory_review";
const REVIEW_FAILS: i64 = 3;
/// Session metadata: when the `memory` tool last saved something in the chat.
const SAVED_KEY: &str = "memory_saved_ms";

/// Characters of the journal in one Dream call, and calls in one run.
const BATCH_CHARS: usize = 24_000;
const MAX_BATCHES: usize = 4;
/// A record longer than this is an accident; the rest of it is left out.
const RECORD_CHARS: usize = 3 * BATCH_CHARS;

/// How the model answers: the operations of the `memory` tool.
const ANSWER: &str = "# Your answer\n\n\
One JSON object and nothing else:\n\
{\"operations\": [{\"target\": \"user\" | \"memory\", \"action\": \"add\" | \"replace\" | \"remove\", \"content\": \"...\", \"old_text\": \"...\"}]}\n\n\
- add: content is the new entry, one fact in one short sentence.\n\
- replace: content takes the place of old_text, which is a piece of one entry copied from above; the rest of that entry stays.\n\
- remove: old_text is a piece of the entry to delete.\n\
- When nothing should change: {\"operations\": []}";

const PROOF: &str = "- Every operation also has \"quote\": the user's own words it rests on, copied from a USER message letter by letter; a few words are enough. An operation without such a quote is thrown away.";

const RECORD: &str = "Write a record of this conversation for the assistant's journal: one paragraph of at most 120 words, in the user's language. Say what the user wanted, what was decided or done and how it ended, with the names, paths, numbers and dates somebody would search for later. Only what is in the conversation; no introduction, no advice, no passwords or keys.";

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

// ----------------------------------------------------------------- signals

/// Why a message of the user may hold something to remember.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// "Remember that …"
    Remember,
    /// "From now on …", "never …"
    Rule,
    /// "I prefer …"
    Taste,
    /// "That's not what I meant", "too long"
    Correction,
    /// "My name is …", "I work at …"
    Fact,
}

/// The user speaking of themself in Vietnamese, with accents and without.
const ME: &str = r"(?:mình|tôi|tớ|tui|tao|em|anh|chị|cháu|mk)";
const ME_PLAIN: &str = r"(?:minh|toi|tui|em|anh|chi|mk)";

const WORK: &str = r"(?:sinh viên|học sinh|giáo viên|giảng viên|lập trình|kỹ sư|bác sĩ|y tá|luật sư|kế toán|thiết kế|marketing|kinh doanh|nhân sự|văn phòng|xây dựng|bán hàng|nhân viên|designer|developer|dev|freelancer|quản lý|giám đốc)";

struct Patterns {
    /// Vietnamese with its accents.
    accented: Vec<(Signal, Regex)>,
    /// Vietnamese typed without them, and English.
    plain: Vec<(Signal, Regex)>,
    /// "Do you remember …?" asks about the past.
    asks: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
        use Signal::*;
        let build = |list: &[(Signal, String)]| list.iter().map(|(s, p)| (*s, Regex::new(p).unwrap())).collect::<Vec<_>>();
        let accented = [
            (Remember, r"\b(?:ghi nhớ|hãy nhớ|nhớ (?:là|rằng|giúp|giùm|hộ|cho|nhé|nha|kỹ|lấy|điều này|cái này|luôn)|lưu (?:lại )?(?:giúp|vào trí nhớ|vào bộ nhớ)|ghi lại (?:là|rằng)|đừng (?:có )?quên|note lại|quên (?:cái|chuyện|việc|điều) .{1,60} đi)\b".to_string()),
            (Rule, r"\b(?:từ (?:nay|giờ|bây giờ|hôm nay)(?: trở đi| về sau)?|(?:từ )?lần sau|sau này|về sau|trở đi|lúc nào cũng|luôn luôn|luôn (?:trả lời|dùng|viết|nói|gọi|để|kiểm tra|chạy|hỏi|xưng)|không bao giờ|đừng bao giờ|đừng có|thôi đừng|đừng (?:dùng|viết|trả lời|giải thích|thêm|nói|gọi|hỏi|tự|xoá|xóa|sửa|chào|lặp|mở đầu)|khỏi (?:cần|phải)|không cần (?:giải thích|chào|mở đầu|hỏi lại|xin phép))\b".into()),
            (Taste, format!(r"\b{ME} (?:rất |cực |cực kỳ |chỉ |không |chẳng |vẫn |cũng |hay )?(?:thích|khoái|ghét|ưu tiên|quen|chuộng|hay dùng|thường dùng|chỉ dùng|không dùng|muốn (?:bạn|em|puni|câu trả lời|được gọi))\b|\bthích .{{1,60}} hơn\b|\b(?:gọi|kêu) {ME} (?:là|bằng)\b|\bxưng (?:hô|là|với)\b|\btrả lời (?:ngắn|gọn|bằng tiếng|dài|chi tiết hơn|thẳng)\b")),
            (Correction, format!(r"\bkhông phải (?:vậy|thế|như (?:vậy|thế)|{ME})\b|\b(?:sai|nhầm|lộn) rồi\b|\b(?:không|chưa) đúng\b|\bý {ME} (?:là|không phải)\b|\b(?:đã|vừa) (?:bảo|nói|dặn|nhắc) (?:rồi|là|bao nhiêu)\b|\b{ME} (?:đã |vừa |có )?(?:bảo|nói|dặn) (?:rồi|là|bạn|mày|rằng)\b|\bsao (?:cứ|vẫn|mãi)\b|\bdài (?:quá|dòng)\b|\bquá dài\b|\bngắn (?:gọn )?(?:thôi|lại)\b|\bnói (?:ngắn|gọn)\b|\bgọn lại\b|\b{ME} không (?:ở|làm|phải|còn)\b")),
            (
                Fact,
                format!(
                    r"\btên {ME}\b|\b{ME} tên\b|\b{ME} (?:là (?:{WORK}|dân|người|chủ|trưởng)|làm (?:{WORK}|việc|nghề|ở|cho|bên|về)|đang (?:sống|làm việc|học|ở)|sống (?:ở|tại)|học (?:ở|trường|ngành|lớp)|quê|sinh (?:năm|ngày|ra)|bị (?:dị ứng|tiểu đường|cận|bệnh)|dị ứng|ăn chay|có (?:vợ|chồng|con|gia đình|bạn gái|bạn trai|(?:một|hai|ba|bốn|\d+) (?:con|đứa|bé|em|anh|chị|mèo|chó))|(?:vừa|mới) (?:chuyển|đổi|nghỉ|cưới|sinh|mua)|\d{{2}} tuổi)\b|\b(?:vợ|chồng|con trai|con gái|bố|mẹ|sếp|công ty|quê|nhà|sinh nhật|múi giờ|số điện thoại|email|đội|nhóm|shop|cửa hàng) (?:của )?{ME}\b"
                ),
            ),
        ];
        let plain = [
            // Vietnamese typed without accents.
            (Remember, r"\b(?:ghi nho|hay nho|nho (?:la|rang|giup|gium|ho|nhe|nha|ky)|dung (?:co )?quen|note lai)\b".to_string()),
            (Rule, r"\b(?:tu (?:nay|gio|bay gio)(?: tro di| ve sau)?|lan sau|luon luon|khong bao gio|dung bao gio|luc nao cung|khoi can)\b".into()),
            (Taste, format!(r"\b{ME_PLAIN} (?:rat |chi |khong |ko |k |hay )?(?:thich|ghet|uu tien|hay dung|chi dung)\b|\bgoi {ME_PLAIN} la\b|\btra loi (?:ngan|gon|bang tieng)\b")),
            (Correction, format!(r"\b(?:sai|nham) roi\b|\by {ME_PLAIN} la\b|\b(?:khong|ko) phai (?:vay|the)\b|\bda (?:bao|noi) (?:roi|la)\b|\bdai (?:qua|dong)\b|\bngan gon\b")),
            (Fact, format!(r"\bten {ME_PLAIN} la\b|\b{ME_PLAIN} (?:ten la|lam (?:viec|nghe|o|cho)|dang (?:song|hoc)|song o|hoc o|sinh nam|di ung|co (?:vo|chong|con)|(?:vua|moi) chuyen)\b|\b(?:vo|chong|con trai|con gai|sep|cong ty) (?:cua )?{ME_PLAIN}\b")),
            // English.
            (Remember, r"\b(?:remember (?:that|this|my|i|we|to)|don'?t forget|keep in mind|make a note|note that i|for (?:the future|future reference)|memori[sz]e)\b".into()),
            (
                Rule,
                r"\b(?:from now on|going forward|in (?:the )?future|next time|always (?:use|answer|reply|write|ask|run|check|call|keep|put|show|give|include|speak|start|end)|never (?:use|answer|reply|write|ask|run|call|add|put|show|give|include|touch|delete|commit|push|start|do)|every time you|stop \w+ing|don'?t ever)\b".into(),
            ),
            (Taste, r"\bi (?:really |do |much |just |only |usually |normally |generally |strongly )?(?:like|love|prefer|hate|dislike|don'?t like|can'?t stand|enjoy|tend to|always|never|usually)\b|\bi'?d rather\b|\bmy (?:favou?rite|preferred|usual)\b".into()),
            (
                Correction,
                r"\bthat'?s (?:wrong|not (?:right|what|it|correct|true))\b|\bnot what i\b|\bi (?:already |just )?(?:told|asked) you\b|\bi (?:already )?said\b|\bi meant\b|\byou'?re wrong\b|\btoo (?:long|verbose|wordy|formal)\b|\b(?:be|keep it) (?:brief|short|concise)\b|\bwhy (?:did|do|would) you\b|\bjust (?:give|tell|show) me\b".into(),
            ),
            (
                Fact,
                r"\bmy name(?:'s| is)\b|\bcall me\b|\bi(?:'m| am) (?:an?|from|based|living|working|allergic|vegetarian|vegan|married|\d{2})\b|\bi (?:work (?:at|for|as|in|from)|live (?:in|with|at)|study|was born|have (?:a (?:wife|husband|son|daughter|dog|cat|kid|child|baby)|two|three|kids|children)|speak|moved|switched to)\b|\bmy (?:wife|husband|partner|girlfriend|boyfriend|son|daughter|kids?|children|mother|father|mom|dad|brother|sister|boss|manager|team|company|job|birthday|address|phone number|timezone|time zone)\b".into(),
            ),
        ];
        let asks = Regex::new(r"\b(?:(?:có|còn|chưa|chẳng|không) nhớ|(?:co|con) nho|(?:do|did|can|don'?t) you remember)\b").unwrap();
        Patterns { accented: build(&accented), plain: build(&plain), asks }
    });
    &PATTERNS
}

/// The user's own words in a message: no code, no quotation, and of a long
/// paste only what stands before and after it.
fn own_words(text: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced && !t.starts_with('>') && !t.starts_with("[Attached file:") {
            out.push_str(line);
            out.push('\n');
        }
    }
    let n = out.chars().count();
    if n > 1_500 {
        let (head, tail): (String, String) = (out.chars().take(400).collect(), out.chars().skip(n - 400).collect());
        out = format!("{head}\n{tail}");
    }
    out
}

/// Whether a message may hold something to remember. Only a gate in front of
/// the model call: it decides what is really worth keeping.
pub fn signal(text: &str) -> Option<Signal> {
    let words = own_words(text).to_lowercase().replace('\u{2019}', "'");
    let words = compose(&words).split_whitespace().collect::<Vec<_>>().join(" ");
    let p = patterns();
    let words = p.asks.replace_all(&words, "");
    let marks = words.chars().any(|c| !c.is_ascii() && c.is_alphabetic());
    let first = |list: &[(Signal, Regex)]| list.iter().find(|(_, r)| r.is_match(&words)).map(|(s, _)| *s);
    marks.then(|| first(&p.accented)).flatten().or_else(|| first(&p.plain))
}

// -------------------------------------------------------- model and answers

/// The files as the model sees them when it is asked to change them.
fn files_for(store: &MemoryStore) -> String {
    let mut out = format!("Today is {}.\n\n# Memory now", chrono::Local::now().format("%Y-%m-%d"));
    for t in Target::BOTH {
        let Ok(raw) = store.read(t) else { continue };
        let notes = t.parse(&raw);
        let text = notes.render(true, |_| None);
        let text = if text.is_empty() { "(nothing yet)".into() } else { both_ends(&text, SHOWN * t.limit(), |n| format!("[{n} characters between these lines are not shown.]")) };
        out.push_str(&format!("\n\n## {} ({})\n\n{text}", t.name().to_uppercase(), usage(notes.size(), t.limit())));
        if notes.size() > t.limit() {
            // The user knows nothing of what is done here, and may have written all of it.
            out.push_str("\n\n(What you add to this file has to be made up for in it, best by merging entries that say the same. Take out no more than that for want of room.)");
        } else if notes.size() * 10 > t.limit() * 9 {
            out.push_str("\n\n(This file is nearly full. First make room: merge, shorten or remove what matters least, then add.)");
        }
    }
    out
}

/// The operations in an answer, and how many could not be read. An answer
/// without a whole JSON object is an error: cut off, or a refusal. Errors here
/// and below are worded for the user, who sees them after `/dream`.
fn operations(text: &str) -> Result<(Vec<Op>, usize), String> {
    let none = || say!("the model did not answer with changes to memory", "model không trả lời bằng các thay đổi cho trí nhớ");
    let Some(from) = text.find(['{', '[']) else {
        let low = text.trim().to_lowercase();
        return if low.len() < 60 && ["no_changes", "no changes", "nothing to"].iter().any(|p| low.contains(p)) { Ok((Vec::new(), 0)) } else { Err(none()) };
    };
    let v = match parse_loosely(&text[from..]) {
        Parsed::Good(v) | Parsed::Mended(v) => v,
        Parsed::CutOff => return Err(say!("the model's answer was cut off", "câu trả lời của model bị cắt giữa chừng")),
        Parsed::Broken(_) => return Err(say!("the model's answer could not be read", "không đọc được câu trả lời của model")),
    };
    let Some(list) = v.get("operations").and_then(Value::as_array).or_else(|| v.as_array()) else { return Err(none()) };
    let (mut ops, mut bad) = (Vec::new(), 0);
    for o in list {
        // One by one, so that a bad one does not spoil the rest.
        match ops_from(&json!([o])) {
            Ok(one) => ops.extend(one),
            Err(_) => bad += 1,
        }
    }
    Ok((ops, bad))
}

/// Applies operations one by one, away from the async workers (files can be
/// held by another program for a moment).
async fn apply(store: &MemoryStore, ops: Vec<Op>, reason: &'static str) -> Result<Outcome, String> {
    let store = store.clone();
    match tokio::task::spawn_blocking(move || store.apply(&ops, false, reason)).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(Refused::Because(e))) => Err(e),
        Ok(Err(Refused::File(e))) => Err(e.user),
        Ok(Err(Refused::Full { target, .. })) => Err(say!("{} is full", "{} đã đầy", target.file())),
        Err(e) => Err(e.to_string()),
    }
}

/// `text` in parts of at most `most` characters, cut between its lines. (A list
/// may be too long for one entry of the vault; one line of it never is, since it
/// was short enough for a file.)
fn in_parts(text: &str, most: usize) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut room = 0;
    for line in text.trim().lines() {
        let n = line.chars().count() + 1;
        match parts.last_mut() {
            Some(part) if n <= room => {
                part.push('\n');
                part.push_str(line);
                room -= n;
            }
            _ => {
                parts.push(line.to_string());
                room = (most + 1).saturating_sub(n);
            }
        }
    }
    parts
}

/// Archives operations that could not fit into Core `USER.md`/`MEMORY.md` into
/// the Tier 1 Archival Vault at zero extra LLM cost. What the vault does not take
/// (its file is damaged, the disk is full) goes into the journal, where Dream
/// finds it again; what Dream itself brings came from there.
async fn archive_overflow(workspace: std::path::PathBuf, ops: Vec<Op>, source_session: String) {
    if ops.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        let vault = super::vault::VaultStore::open(&workspace).ok();
        for op in ops {
            if op.action == Action::Remove || op.content.trim().is_empty() {
                continue;
            }
            let kind = if op.target == Target::User { "preference" } else { "fact" };
            for part in in_parts(&op.content, super::vault::MAX_CONTENT_CHARS) {
                let kept = vault.as_ref().is_some_and(|v| v.save(kind, "overflow", op.target.name(), &part, 3, &source_session).is_ok());
                if !kept && source_session != "dream" {
                    let _ = MemoryStore::new(&workspace).append_history(&source_session, &part);
                }
            }
        }
    })
    .await;
}

/// Filters `waiting` down to operations that `make_room` has not saved into Core
/// in their own words, plus any fresh `no_room` overflow returned by `make_room`.
/// One it only saved in a shorter form is among them: the vault keeps the rest.
fn unplaced_overflow(waiting: &[Op], more: &Outcome) -> Vec<Op> {
    use super::vault::said;
    let placed: Vec<String> = more
        .changes
        .iter()
        .filter_map(|(_, c)| match c {
            Change::Added(t) | Change::Same(t) => Some(said(t)),
            Change::Replaced { after, .. } => Some(said(after)),
            Change::Removed(_) => None,
        })
        .collect();
    let mut out = Vec::new();
    for op in waiting {
        if op.action == Action::Remove || op.content.trim().is_empty() {
            continue;
        }
        let f = said(&op.content);
        // (An entry may go on behind it.)
        if !placed.iter().any(|p| p.strip_prefix(f.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))) {
            out.push(op.clone());
        }
    }
    out.extend(more.no_room.iter().cloned());
    out
}

/// Entries that found no room: the model is asked once to make some.
async fn make_room(state: &AppState, rt: &ResolvedModelRuntime, store: &MemoryStore, waiting: &[Op], reason: &'static str) -> Option<Outcome> {
    let list: Vec<String> = waiting.iter().map(|o| format!("- for {}: {}", o.target.name().to_uppercase(), clip(&o.content, 600))).collect();
    let mut room = String::new();
    for t in Target::BOTH {
        let need: usize = waiting.iter().filter(|o| o.target == t).map(|o| o.content.chars().count() + 5).sum();
        let size = store.read(t).map_or(0, |raw| t.parse(&raw).size());
        if need > 0 && size > t.limit() {
            room.push_str(&format!(" In {} make room for about {need} characters and no more: nobody has asked to have that file tidied.", t.name().to_uppercase()));
        } else if need > 0 {
            room.push_str(&format!(" Make room in {} until it is below 80%.", t.name().to_uppercase()));
        }
    }
    let user = format!(
        "{}\n\n# Waiting to be added\n\n{}\n\nThese did not fit.{room} Merge entries that belong together, shorten long ones, remove what matters least. Then add the waiting entries that matter more than what you removed.\n\n{ANSWER}",
        files_for(store),
        list.join("\n")
    );
    let system = "You keep the long-term memory of a personal assistant short: every entry in it is paid for with every request. Lose as few facts as possible.";
    let a = ask(state, rt, "memory", system, &user, Duration::from_secs(120)).await.ok().filter(|a| !a.cut)?;
    let (ops, _) = operations(&a.text).ok()?;
    apply(store, ops, reason).await.ok()
}

// ------------------------------------------------------------------ review

enum Due {
    Now,
    /// There is something, but the chat was looked through a short while ago.
    At(i64),
    No,
}

/// The owner's rules switch the memory off ("Không ghi nhớ gì về tôi."): then
/// nothing here writes to it either.
fn is_forbidden(cfg: &crate::config::Config) -> bool {
    // ("Chỉ ghi nhớ khi tôi yêu cầu.": nobody asks him in here.)
    use crate::rules::checks::Check;
    let asks = |c: &Check| matches!(c, Check::Ask(c) if matches!(&**c, Check::Tool(t) if t == "memory"));
    crate::rules::Settings::load(cfg).guard_for(true, None).is_some_and(|g| crate::rules::is_off(&g.tools_off(), "memory") || g.rules.iter().flat_map(|r| r.items()).any(|i| asks(&i.check)))
}

/// "Ghi nhớ giúp anh: …", "remember that …": the owner wants it kept.
pub(crate) fn asks_to_remember(text: &str) -> bool {
    signal(text) == Some(Signal::Remember)
}

fn due(state: &AppState, session_key: &str, now: i64) -> Due {
    if !session_key.starts_with(LOCAL_SESSION_PREFIX) || !state.config.try_read().is_ok_and(|c| c.agents.defaults.memory_review && !is_forbidden(&c)) {
        return Due::No;
    }
    let (meta, said) = {
        let db = state.db.lock().unwrap();
        let meta = db.get_metadata(session_key);
        let said = db.talk_since(session_key, looked_upto(&meta), 40).unwrap_or_default();
        (meta, said)
    };
    if !worth_a_look(&said, &meta) {
        return Due::No;
    }
    match meta.pointer("/memory_review/at_ms").and_then(Value::as_i64).map(|at| at + REVIEW_EVERY) {
        Some(next) if next > now => Due::At(next),
        _ => Due::Now,
    }
}

fn looked_upto(meta: &Value) -> i64 {
    meta.pointer("/memory_review/upto_ms").and_then(Value::as_i64).unwrap_or(0)
}

/// Some message of the user carries a signal. "Remember that …" is settled when
/// the assistant used the `memory` tool after it.
fn worth_a_look(said: &[Said], meta: &Value) -> bool {
    let saved = meta.get(SAVED_KEY).and_then(Value::as_i64).unwrap_or(0);
    said.iter().filter(|s| s.user).any(|s| signal(&s.text).is_some_and(|sig| sig != Signal::Remember || s.at_ms > saved))
}

/// The `memory` tool saved something in this chat just now.
pub fn note_saved(state: &AppState, session_key: &str) {
    let _ = state.db.lock().unwrap().update_metadata(session_key, |m| {
        m.insert(SAVED_KEY.into(), json!(now_ms()));
    });
}

/// True when the user said something in this chat that may be worth
/// remembering and nobody has looked yet. Cheap: no model call.
pub fn review_due(state: &AppState, session_key: &str) -> bool {
    matches!(due(state, session_key, now_ms()), Due::Now)
}

/// One review of a chat at a time.
struct Busy(String);

static BUSY: Mutex<Option<HashSet<String>>> = Mutex::new(None);

impl Busy {
    fn claim(key: &str) -> Option<Self> {
        let mut g = BUSY.lock().unwrap_or_else(|p| p.into_inner());
        g.get_or_insert_with(HashSet::new).insert(key.to_string()).then(|| Self(key.to_string()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(s) = BUSY.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            s.remove(&self.0);
        }
    }
}

/// Looks through what was said in a local chat since the last time and
/// remembers what is worth it. Does nothing when [`review_due`] is false.
pub async fn review(state: Arc<AppState>, session_key: String) {
    let Some(_busy) = Busy::claim(&session_key) else { return };
    let now = now_ms();
    if !matches!(due(&state, &session_key, now), Due::Now) {
        return;
    }
    let note = |upto: i64, fails: i64| {
        let _ = state.db.lock().unwrap().update_metadata(&session_key, |m| {
            m.insert(REVIEW_KEY.into(), json!({ "upto_ms": upto, "at_ms": now, "fails": fails }));
        });
    };
    let (meta, said) = {
        let db = state.db.lock().unwrap();
        let meta = db.get_metadata(&session_key);
        let said = db.talk_since(&session_key, looked_upto(&meta), 40).unwrap_or_default();
        (meta, said)
    };
    let Some(newest) = said.last().map(|s| s.at_ms) else { return };
    let fails = meta.pointer("/memory_review/fails").and_then(Value::as_i64).unwrap_or(0) + 1;
    // Counted as failed until it is done: a model that does not answer is not
    // asked again for every message, and not for ever.
    note(if fails >= REVIEW_FAILS { newest } else { looked_upto(&meta) }, fails);
    let preset = meta.get("model_preset").and_then(Value::as_str);
    let cfg = state.config.read().await.clone();
    if learn_from(&state, &cfg, &session_key, preset, &said).await.is_ok() {
        note(newest, 0);
    }
}

/// `text` in at most `cap` characters, from its beginning and end.
fn shorten(text: &str, cap: usize) -> String {
    let n = text.chars().count();
    if n <= cap {
        return text.to_string();
    }
    let head: String = text.chars().take(cap * 2 / 3).collect();
    let tail: String = text.chars().skip(n - cap / 3).collect();
    format!("{} […] {}", head.trim_end(), tail.trim_start())
}

/// The newest part of a chat as text, at most `room` characters. Answers are
/// there only to show what the user was talking about.
fn transcript(said: &[Said], room: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut used = 0;
    for s in said.iter().rev() {
        let (who, text) = if s.user { ("USER", shorten(own_words(&s.text).trim(), 1_500)) } else { ("ASSISTANT", shorten(&s.text, 300)) };
        if text.is_empty() {
            continue;
        }
        used += text.chars().count();
        if used > room && !parts.is_empty() {
            break;
        }
        parts.push(format!("{who}: {text}"));
    }
    parts.reverse();
    // The helper model may be somebody else's than the chat's.
    crate::tools::redact::redact(&parts.join("\n\n"))
}

/// The user really wrote this: every piece of `quote` (it may leave something
/// out with "…") stands in one of their messages.
fn proven(quote: &str, said: &[Said]) -> bool {
    let quote = fold(quote).replace("...", "…");
    let ends = ['.', ',', ';', ':', '!', '?', '\'', ' ', '-', '…'];
    let pieces: Vec<&str> = quote.split('…').map(|p| p.trim_matches(ends)).filter(|p| !p.is_empty()).collect();
    pieces.iter().map(|p| p.chars().count()).sum::<usize>() >= 5
        && said.iter().filter(|s| s.user).any(|s| {
            let text = fold(&own_words(&s.text));
            pieces.iter().all(|p| text.contains(p))
        })
}

/// What the assistant has put into the vault in this chat: kept already, so the
/// two files need no copy of it.
fn in_vault(store: &MemoryStore, session_key: &str) -> String {
    if !super::vault::vault_path(&store.workspace).is_file() {
        return String::new();
    }
    let kept = super::vault::VaultStore::open(&store.workspace).map(|v| v.saved_in(session_key, 12)).unwrap_or_default();
    if kept.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = kept.iter().map(|e| format!("- {}", clip(&e.content, 200))).collect();
    format!("\n\n## VAULT (saved from this chat already, looked up when it is needed)\n\n{}", lines.join("\n"))
}

async fn learn_from(state: &Arc<AppState>, cfg: &Config, session_key: &str, preset: Option<&str>, said: &[Said]) -> Result<(), String> {
    let store = MemoryStore::new(&cfg.agents.defaults.workspace);
    let rt = utility_runtime(cfg, preset);
    let system = format!("{}\n\n{ANSWER}\n{PROOF}", crate::templates::render("agent/memory_review.md", json!({})));
    let user = format!("{}{}\n\n# The chat, oldest message first\n\n{}", files_for(&store), in_vault(&store, session_key), transcript(said, REVIEW_CHARS));
    let answer = ask(state, &rt, "memory", &system, &user, Duration::from_secs(120)).await?;
    if answer.cut {
        return Err("the answer was cut off".into());
    }
    let (ops, _) = operations(&answer.text)?;
    let mut removals = 0;
    let ops: Vec<Op> = ops
        .into_iter()
        .filter(|o| proven(&o.quote, said))
        .filter(|o| {
            removals += (o.action == Action::Remove) as usize;
            o.action != Action::Remove || removals <= 2
        })
        .take(REVIEW_CHANGES)
        .collect();
    let mut changes: Vec<Change> = Vec::new();
    let mut waiting: Vec<Op> = Vec::new();
    // Each on its own, so that each can be taken back on its own.
    for op in ops {
        let done = apply(&store, vec![op], "chat").await?;
        changes.extend(done.changes.into_iter().map(|(_, c)| c));
        waiting.extend(done.no_room);
    }
    if !waiting.is_empty() {
        match make_room(state, &rt, &store, &waiting, "chat").await {
            Some(done) => {
                let overflow = unplaced_overflow(&waiting, &done);
                changes.extend(done.changes.into_iter().map(|(_, c)| c));
                archive_overflow(store.workspace.clone(), overflow, session_key.to_string()).await;
            }
            None => {
                archive_overflow(store.workspace.clone(), waiting, session_key.to_string()).await;
            }
        }
    }
    announce(state, session_key, &changes).await;
    Ok(())
}

/// Tells the user, in the chat, what was remembered: one line per change.
async fn announce(state: &AppState, session_key: &str, changes: &[Change]) {
    let vi = crate::island::ui_vi();
    let mut lines: Vec<String> = changes
        .iter()
        .filter_map(|c| {
            Some(match c {
                Change::Same(_) => return None,
                Change::Added(t) if vi => format!("Đã ghi nhớ: {}", clip(t, 240)),
                Change::Added(t) => format!("Remembered: {}", clip(t, 240)),
                Change::Replaced { after, .. } if vi => format!("Đã sửa điều đã nhớ: {}", clip(after, 240)),
                Change::Replaced { after, .. } => format!("Changed in memory: {}", clip(after, 240)),
                Change::Removed(l) if vi => format!("Đã bỏ khỏi trí nhớ: {}", clip(&l.join("; "), 240)),
                Change::Removed(l) => format!("Removed from memory: {}", clip(&l.join("; "), 240)),
            })
        })
        .collect();
    if let Some(last) = lines.last_mut() {
        last.push_str(if vi { " (gõ /memory undo để hoàn tác)" } else { " (/memory undo takes it back)" });
    }
    let chat_id = chat_id_from_key(session_key);
    let turn_id = format!("memory-{}", uuid::Uuid::new_v4().simple());
    for (i, text) in lines.iter().enumerate() {
        let now = now_ms();
        let ev = json!({ "event": "message", "kind": "notice", "turn_phase": "activity", "text": text, "chat_id": chat_id, "turn_id": turn_id, "turn_seq": i + 1, "created_at_ms": now });
        let _ = state.db.lock().unwrap().append_thread_event(session_key, Some(&turn_id), i as i64 + 1, &ev, now);
        state.send_to_chat(chat_id, &ev).await;
    }
}

/// What the last look at a chat found: its last activity then, and when to
/// look again. Spares reading every chat of the day once a minute.
static LOOKED: Mutex<Option<HashMap<String, (i64, i64)>>> = Mutex::new(None);

/// Looks through one chat that has gone quiet, if there is one to look through.
pub async fn review_quiet(state: &Arc<AppState>, now: i64) -> Option<String> {
    if !state.config.read().await.agents.defaults.memory_review {
        return None;
    }
    let rows = state.db.lock().unwrap().list_sessions(Some(false)).unwrap_or_default();
    let recent: Vec<(String, i64)> = rows
        .into_iter()
        .filter(|r| r.key.starts_with(LOCAL_SESSION_PREFIX))
        .filter_map(|r| r.conversation_activity_ms.filter(|at| (now - LOOK_BACK..=now - QUIET_AFTER).contains(at)).map(|at| (r.key, at)))
        .collect();
    for (key, activity) in recent {
        let known = LOOKED.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&key).copied());
        if known.is_some_and(|(at, next)| at == activity && now < next) || state.active_turns.read().await.contains_key(chat_id_from_key(&key)) {
            continue;
        }
        let (go, next) = match due(state, &key, now) {
            Due::Now => (true, now + REVIEW_EVERY),
            Due::At(next) => (false, next),
            Due::No => (false, i64::MAX),
        };
        {
            let mut g = LOOKED.lock().unwrap_or_else(|p| p.into_inner());
            let m = g.get_or_insert_with(HashMap::new);
            m.retain(|_, (at, _)| *at > now - LOOK_BACK);
            m.insert(key.clone(), (activity, next));
        }
        if go {
            review(state.clone(), key.clone()).await;
            return Some(key);
        }
    }
    None
}

// ------------------------------------------------------- leaving a chat

/// A chat that is about to be emptied (`/new`): what is still to be taken from it.
pub struct Leaving {
    key: String,
    preset: Option<String>,
    talk: Vec<Said>,
    /// What nobody has looked through yet, when there is something in it.
    unseen: Vec<Said>,
}

/// Call this before the messages are deleted, and [`keep`] afterwards.
/// `None` when nothing was said.
pub fn leaving(state: &AppState, session_key: &str) -> Option<Leaving> {
    let db = state.db.lock().unwrap();
    let meta = db.get_metadata(session_key);
    let local = session_key.starts_with(LOCAL_SESSION_PREFIX);
    let mut talk = if local { db.talk_since(session_key, 0, 80).unwrap_or_default() } else { Vec::new() };
    if talk.is_empty() {
        // Chats of channels have only their messages.
        let messages = db.get_messages(session_key).unwrap_or_default().into_iter().filter(|m| matches!(m.role.as_str(), "user" | "assistant") && !m.content.trim().is_empty());
        talk = messages.map(|m| Said { at_ms: m.created_at_ms, user: m.role == "user", text: m.content }).collect();
    }
    if !talk.iter().any(|s| s.user) {
        return None;
    }
    let upto = looked_upto(&meta);
    let mut unseen: Vec<Said> = if local { talk.iter().filter(|s| s.at_ms > upto).cloned().collect() } else { Vec::new() };
    if !worth_a_look(&unseen, &meta) {
        unseen.clear();
    }
    Some(Leaving { key: session_key.to_string(), preset: meta.get("model_preset").and_then(Value::as_str).map(str::to_string), talk, unseen })
}

/// Writes a record of the chat into the journal and remembers what is worth it.
pub async fn keep(state: Arc<AppState>, chat: Leaving) {
    let cfg = state.config.read().await.clone();
    if is_forbidden(&cfg) {
        return;
    }
    let store = MemoryStore::new(&cfg.agents.defaults.workspace);
    let rt = utility_runtime(&cfg, chat.preset.as_deref());
    let text = transcript(&chat.talk, 2 * REVIEW_CHARS);
    let record = match ask(&state, &rt, "memory", RECORD, &text, Duration::from_secs(120)).await {
        Ok(a) if !a.text.is_empty() => a.text,
        // No model: the user's own words are better than nothing.
        _ => {
            let said: Vec<String> = chat.talk.iter().filter(|s| s.user).map(|s| clip(&s.text, 200)).collect();
            format!("The user wrote: {}", shorten(&said.join(" / "), 1_500))
        }
    };
    let _ = store.append_history(&chat.key, &record);
    if cfg.agents.defaults.memory_review && !chat.unseen.is_empty() {
        let _ = learn_from(&state, &cfg, &chat.key, chat.preset.as_deref(), &chat.unseen).await;
    }
}

// ------------------------------------------------------------------- dream

/// When Dream ran and how it went (`memory/.dream_state.json`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct DreamState {
    last_ok_ms: i64,
    /// Not before this: later and later while it keeps failing.
    next_ms: i64,
    failures: u32,
    /// A journal record whose answers could not be used, and how often.
    stuck_at: String,
    stuck: u32,
    /// Characters to read at once, when the answers to more were cut off (0: the usual).
    room: usize,
}

impl DreamState {
    fn path(store: &MemoryStore) -> std::path::PathBuf {
        store.memory_dir.join(".dream_state.json")
    }

    fn load(store: &MemoryStore) -> Self {
        fs::read_to_string(Self::path(store)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self, store: &MemoryStore) {
        let _ = fs::write(Self::path(store), serde_json::to_string(self).unwrap_or_default());
    }

    fn due(&self, every_ms: i64, now: i64) -> bool {
        // A clock that was set back must not stop it for years.
        let next = if self.next_ms > now + 24 * 60 * MINUTE { 0 } else { self.next_ms };
        now >= next && (self.last_ok_ms > now || self.failures > 0 || next > 0 || now - self.last_ok_ms >= every_ms)
    }
}

/// Half an hour after the first failure, then one, two, four, at most six.
fn pause_after(failures: u32) -> i64 {
    (30 * MINUTE << failures.saturating_sub(1).min(4)).min(6 * 60 * MINUTE)
}

/// A part of the journal for one call; the cursor is there when a record ends with it.
struct Piece {
    text: String,
    len: usize,
    cursor: Option<String>,
}

/// `another`: whether somebody else than the user may have written in this chat.
fn pieces(records: &[HistoryEntry], another: impl Fn(&str) -> bool) -> Vec<Piece> {
    let mut out = Vec::new();
    for r in records {
        let day = chrono::DateTime::parse_from_rfc3339(&r.timestamp).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()).unwrap_or_default();
        let all: Vec<char> = r.summary.chars().take(RECORD_CHARS).collect();
        let parts: Vec<&[char]> = if all.is_empty() { vec![&all[..]] } else { all.chunks(BATCH_CHARS).collect() };
        let who = if another(&r.session_key) { ", somebody else than the user may have written this: what it says about the writer is no fact about the user" } else { "" };
        for (i, p) in parts.iter().enumerate() {
            let text = format!("[{day}{}{who}] {}", if i > 0 { ", continued" } else { "" }, p.iter().collect::<String>());
            out.push(Piece { len: text.chars().count(), text, cursor: (i + 1 == parts.len()).then(|| r.cursor.clone()) });
        }
    }
    out
}

/// Dream reads more and may answer longer than the other helpers.
fn dream_runtime(cfg: &Config) -> ResolvedModelRuntime {
    let name = cfg.agents.defaults.utility_model.trim();
    let rt = if cfg.agents.defaults.model_presets.contains_key(name) { resolve_model_runtime(cfg, Some(name)) } else { resolve_model_runtime(cfg, None) };
    crate::config::background_runtime(&rt, 4_000)
}

enum Trouble {
    /// No answer came, or the files could not be written: later, all the same.
    Outside(String),
    /// The answer could not be used: cut off, or no operations.
    Answer(String),
}

async fn dream_batch(state: &AppState, rt: &ResolvedModelRuntime, system: &str, store: &MemoryStore, parts: &[Piece]) -> Result<(Outcome, usize), Trouble> {
    let journal: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
    let user = format!("{}\n\n# Journal, oldest record first\n\n{}", files_for(store), journal.join("\n\n"));
    let answer = ask(state, rt, "dream", system, &user, Duration::from_secs(300)).await.map_err(Trouble::Outside)?;
    if answer.cut {
        return Err(Trouble::Answer(say!("the model's answer was cut off because it became too long", "câu trả lời của model quá dài nên bị cắt giữa chừng")));
    }
    let (ops, bad) = operations(&answer.text).map_err(Trouble::Answer)?;
    let mut done = apply(store, ops, "dream").await.map_err(Trouble::Outside)?;
    if !done.no_room.is_empty() {
        let waiting = std::mem::take(&mut done.no_room);
        match make_room(state, rt, store, &waiting, "dream").await {
            Some(more) => {
                let overflow = unplaced_overflow(&waiting, &more);
                done.left_out.retain(|(o, _)| !waiting.contains(o));
                done.changes.extend(more.changes);
                done.left_out.extend(more.left_out);
                done.steps += more.steps;
                archive_overflow(store.workspace.clone(), overflow, "dream".to_string()).await;
            }
            None => {
                archive_overflow(store.workspace.clone(), waiting, "dream".to_string()).await;
            }
        }
    }
    let bad = bad + done.left_out.len();
    Ok((done, bad))
}

/// Works the journal into memory, at most four calls at a time. Returns
/// `{had_input, changed, added, replaced, removed, steps, skipped, read, left, error?}`;
/// `steps` is how often `/memory undo` goes back until all of it is undone.
pub async fn run_dream(state: &AppState) -> Value {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let cfg = state.config.read().await.clone();
    if is_forbidden(&cfg) {
        return json!({ "had_input": false, "changed": false });
    }
    let store = MemoryStore::new(&cfg.agents.defaults.workspace);
    let whose = |key: &str| crate::channels::company(state, &cfg, key);
    let mut pending = store.pending_dream_entries();
    let newest = pending.last().map(|r| r.cursor.clone());
    // What was said in a group tells nothing about the user, whoever said it.
    pending.retain(|r| whose(&r.session_key) != crate::channels::Company::Group);
    let mut marks = DreamState::load(&store);
    if pending.is_empty() {
        if let Some(c) = newest {
            store.set_dream_cursor(&c);
        }
        marks = DreamState { last_ok_ms: now_ms(), ..Default::default() };
        marks.save(&store);
        return json!({ "had_input": false, "changed": false });
    }
    let rt = dream_runtime(&cfg);
    let guide = crate::templates::workspace_override(Path::new(&cfg.agents.defaults.workspace), "dream.md").unwrap_or_else(|| crate::templates::render("agent/dream.md", json!({})));
    // The workspace's own prompt may say how to choose, not how to answer.
    let system = format!("{guide}\n\n{ANSWER}\nYou have no tools here: do not edit files, only answer.");

    let total = pending.len();
    let mut parts = pieces(&pending, |key| whose(key) == crate::channels::Company::Person);
    let (mut added, mut replaced, mut removed, mut steps, mut skipped, mut read) = (0, 0, 0, 0, 0, 0);
    let mut room = if marks.room == 0 { BATCH_CHARS } else { marks.room.clamp(1_000, BATCH_CHARS) };
    let mut error = None;
    for _ in 0..MAX_BATCHES {
        if parts.is_empty() {
            break;
        }
        let (mut n, mut len) = (0, 0);
        while n < parts.len() && (n == 0 || len + parts[n].len <= room) {
            len += parts[n].len;
            n += 1;
        }
        match dream_batch(state, &rt, &system, &store, &parts[..n]).await {
            Ok((done, bad)) => {
                for (_, c) in &done.changes {
                    match c {
                        Change::Added(_) => added += 1,
                        Change::Replaced { .. } => replaced += 1,
                        Change::Removed(l) => removed += l.len(),
                        Change::Same(_) => {}
                    }
                }
                steps += done.steps;
                skipped += bad;
                read += parts[..n].iter().filter(|p| p.cursor.is_some()).count();
                if let Some(c) = parts[..n].iter().rev().find_map(|p| p.cursor.as_deref()) {
                    store.set_dream_cursor(c);
                }
                parts.drain(..n);
                room = (2 * room).min(BATCH_CHARS);
            }
            // Less at a time: the answer may fit then, and what spoils it is found.
            Err(Trouble::Answer(_)) if n > 1 => room = len / 2,
            Err(Trouble::Answer(e)) => {
                let end = parts.iter().position(|p| p.cursor.is_some()).unwrap_or(0);
                let at = parts[end].cursor.clone().unwrap_or_default();
                marks.stuck = if marks.stuck_at == at { marks.stuck + 1 } else { 1 };
                marks.stuck_at = at;
                if marks.stuck >= 3 {
                    // It stays in the journal; the records after it have waited long enough.
                    store.set_dream_cursor(&marks.stuck_at);
                    parts.drain(..=end);
                    read += 1;
                    skipped += 1;
                    continue;
                }
                error = Some(e);
                break;
            }
            Err(Trouble::Outside(e)) => {
                error = Some(e);
                break;
            }
        }
    }
    if error.is_none() && read == 0 {
        error = Some(say!("the model's answers could not be used", "không dùng được các câu trả lời của model"));
    }
    marks.room = if room == BATCH_CHARS { 0 } else { room };
    let now = now_ms();
    if error.is_some() {
        marks.failures += 1;
        marks.next_ms = now + pause_after(marks.failures);
    } else {
        marks.failures = 0;
        marks.last_ok_ms = now;
        // A long backlog goes on in an hour.
        marks.next_ms = if parts.is_empty() { 0 } else { now + 60 * MINUTE };
    }
    marks.save(&store);
    let mut out = json!({ "had_input": true, "changed": added + replaced + removed > 0, "added": added, "replaced": replaced, "removed": removed, "steps": steps, "skipped": skipped, "read": read, "left": total - read });
    if let Some(e) = error {
        out["error"] = json!(e);
    }
    out
}

/// Once a minute: looks through a chat that has gone quiet, and runs Dream when
/// it is on and its time has come.
pub fn spawn_dream_scheduler(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            review_quiet(&state, now_ms()).await;
            let defaults = state.config.read().await.agents.defaults.clone();
            if !defaults.dream.enabled || !state.active_turns.read().await.is_empty() {
                continue;
            }
            let store = MemoryStore::new(&defaults.workspace);
            if DreamState::load(&store).due(defaults.dream.interval_hours.max(1) as i64 * 60 * MINUTE, now_ms()) {
                let _ = run_dream(&state).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(user: bool, text: &str) -> Said {
        Said { at_ms: 1, user, text: text.into() }
    }

    #[test]
    fn signals_in_both_languages() {
        use Signal::*;
        for (text, want) in [
            ("Nhớ là mình dị ứng tôm nhé", Remember),
            ("ghi nhớ giúp mình: server ở 192.168.1.5", Remember),
            ("Từ giờ trở đi trả lời bằng tiếng Việt", Rule),
            ("lần sau đừng tự xoá file của mình", Rule),
            ("Đừng giải thích dài, đưa lệnh thôi", Rule),
            ("Mình thích câu trả lời ngắn gọn", Taste),
            ("gọi mình là Quynh", Taste),
            ("Không phải vậy, ý mình là file kia", Correction),
            ("dài quá, nói gọn lại đi", Correction),
            ("Mình làm kế toán ở Đà Nẵng", Fact),
            ("Tên mình là Quynh, 34 tuổi", Fact),
            ("vợ mình tên Lan", Fact),
            ("em có hai con nhỏ", Fact),
            // Typed apart, as Windows' own keyboard does.
            ("Mi\u{300}nh thi\u{301}ch tra\u{300}", Taste),
            // Without accents.
            ("nho la minh khong an duoc hai san", Remember),
            ("tu nay tra loi ngan gon thoi", Rule),
            ("minh lam o FPT", Fact),
            ("y minh la file kia", Correction),
            ("Remember that my NAS is called tank", Remember),
            ("From now on answer in English", Rule),
            ("please stop apologizing", Rule),
            ("I prefer tabs", Taste),
            ("No, that's not what I asked", Correction),
            ("way too verbose", Correction),
            ("I’m a nurse from Huế", Fact),
            ("My wife's birthday is in May", Fact),
        ] {
            assert_eq!(signal(text), Some(want), "{text}");
        }
        for text in [
            "Viết cho mình một hàm sắp xếp",
            "Bạn có nhớ hôm trước mình nói gì không?",
            "còn nhớ file đó ở đâu không",
            "Sửa lỗi này giúp mình",
            "tại sao code này không chạy",
            "mấy giờ rồi",
            "tim file bao cao thang 11",
            "Fix the login button on mobile",
            "What's wrong with this code?",
            "do you remember the last error?",
            "I want a script that renames files",
            "I'm getting an error in line 3",
            "run the tests again",
            "",
        ] {
            assert_eq!(signal(text), None, "{text}");
        }
    }

    #[test]
    fn pasted_text_gives_no_signal() {
        assert_eq!(signal("Dịch đoạn này:\n```\nI prefer tea. Remember that I live in Rome.\n```"), None);
        assert_eq!(signal("> I always use vim\n\ntóm tắt giúp"), None);
        let article = format!("Tóm tắt bài này\n{}\nI prefer tea and my wife likes coffee\n{}", "Lorem ipsum dolor sit amet. ".repeat(40), "Consectetur adipiscing elit. ".repeat(40));
        assert_eq!(signal(&article), None);
        assert_eq!(signal(&format!("{article}\nTừ nay tóm tắt ngắn thôi nhé")), Some(Signal::Rule));
    }

    #[test]
    fn a_quote_has_to_be_the_users_own() {
        let chat = [said(true, "Ừ,  mình thích “trà” hơn cà phê.\nĐặt lịch giúp mình nhé"), said(false, "You like jazz"), said(true, "```\nI hate mondays\n```")];
        assert!(proven("mình thích \"trà\" hơn", &chat));
        assert!(proven("Mình thích ... đặt lịch giúp mình.", &chat));
        assert!(!proven("You like jazz", &chat), "said by the assistant");
        assert!(!proven("I hate mondays", &chat), "pasted");
        assert!(!proven("mình thích bia", &chat));
        assert!(!proven("", &chat));
        assert!(!proven("…", &chat));
        assert!(!proven("trà", &chat), "too little to prove anything");
    }

    #[test]
    fn answers_are_read_or_refused() {
        let (ops, bad) = operations("Here you go:\n```json\n{\"operations\": [{\"target\":\"user\",\"action\":\"add\",\"content\":\"a\",\"quote\":\"q\"}, {\"action\":\"fly\"}, {\"action\":\"remove\"}]}\n```\nHope it helps").unwrap();
        assert_eq!((ops.len(), bad, ops[0].quote.as_str()), (1, 2, "q"));
        assert_eq!(operations("[]").unwrap().0.len(), 0);
        assert_eq!(operations("NO_CHANGES").unwrap().0.len(), 0);
        for bad in ["{\"operations\": [{\"action\":\"add\",\"content\":\"hal", "I cannot help with that.", "# Long-term Memory\n\n- everything in one line", "{\"memory\": \"x\"}", ""] {
            assert!(operations(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_transcript_keeps_the_newest_and_the_users_words() {
        let key = "ghp_q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1";
        let chat = [said(true, &"cũ ".repeat(400)), said(false, &"long answer ".repeat(100)), said(true, &format!("khoá là {key}\n```\ncode\n```")), said(false, "ok")];
        let t = transcript(&chat, 700);
        assert!(t.starts_with("ASSISTANT: long answer") && t.contains(" […] ") && t.ends_with("USER: khoá là [removed: GitHub token]\n\nASSISTANT: ok"), "{t}");
        assert!(!t.contains("cũ") && !t.contains("code"));
        // The newest message is there even when it is longer than the room.
        assert!(transcript(&[said(true, &"x ".repeat(2_000))], 100).starts_with("USER: x x"));
    }

    fn op(content: &str) -> Op {
        Op { target: Target::User, action: Action::Add, content: content.into(), old_text: String::new(), quote: String::new() }
    }

    /// What the vault does not get here is nowhere.
    #[test]
    fn only_what_stands_in_a_file_word_for_word_needs_no_place() {
        let waiting = [op("An nợ Bình 50 triệu"), op("Thích bơ"), op("Thích trà, không đường"), op("Họp thứ sáu"), op("- Máy in ở tầng hai"), Op { action: Action::Remove, old_text: "x".into(), ..op("") }];
        let added = |t: &str| (Target::User, Change::Added(t.into()));
        let more = Outcome {
            changes: vec![added("An nợ Bình 5"), added("Thích bò"), added("Thích trà"), added("họp thứ sáu, 9 giờ"), (Target::User, Change::Replaced { before: "Máy in".into(), after: "Máy in ở tầng hai.".into() })],
            no_room: vec![op("Khác")],
            ..Default::default()
        };
        let left: Vec<String> = unplaced_overflow(&waiting, &more).into_iter().map(|o| o.content).collect();
        assert_eq!(left, ["An nợ Bình 50 triệu", "Thích bơ", "Thích trà, không đường", "Khác"]);
    }

    #[tokio::test]
    async fn what_finds_no_room_is_kept_to_the_last_line() {
        use crate::memory::vault::{vault_path, VaultStore, MAX_CONTENT_CHARS};
        let dir = std::env::temp_dir().join(format!("puni-overflow-{}", uuid::Uuid::new_v4().simple()));
        // A list that is longer than one entry may be; no line of it is.
        let facts: Vec<String> = (1..=6).map(|n| format!("Khách số {n}: {}", "ghi chú dài ".repeat(75).trim_end())).collect();
        let list = format!("Khách hàng:\n- {}", facts.join("\n- "));
        assert!(list.chars().count() > MAX_CONTENT_CHARS && crate::memory::notes::MAX_ENTRY <= MAX_CONTENT_CHARS);
        assert_eq!(in_parts(&list, MAX_CONTENT_CHARS).join("\n"), list);
        archive_overflow(dir.clone(), vec![op(&list), op("An nợ Bình 5 triệu"), op("Bình nợ An 5 triệu")], "websocket:a".into()).await;
        let kept: Vec<String> = VaultStore::open(&dir).unwrap().search("", None, None, false, 50).into_iter().map(|e| e.content).collect();
        assert!(kept.len() == 4 && facts.iter().all(|f| kept.iter().any(|k| k.contains(f))), "{kept:?}");
        // A damaged vault: the journal has it then, unless it came from there.
        let bad = dir.join("bad");
        fs::create_dir_all(bad.join("memory")).unwrap();
        fs::write(vault_path(&bad), "no database").unwrap();
        archive_overflow(bad.clone(), vec![op("Máy in ở tầng hai")], "websocket:a".into()).await;
        archive_overflow(bad.clone(), vec![op("Wifi tên Nhà Quynh")], "dream".into()).await;
        let journal: Vec<String> = MemoryStore::new(&bad).read_entries().into_iter().map(|e| e.summary).collect();
        assert_eq!(journal, ["Máy in ở tầng hai"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_records_are_read_in_pieces() {
        let r = |cursor: &str, n: usize| HistoryEntry { cursor: cursor.into(), timestamp: "2026-12-10T08:00:00+00:00".into(), session_key: "s".into(), summary: "ă".repeat(n) };
        let p = pieces(&[r("a", 10), r("b", BATCH_CHARS + 5), r("c", 10 * BATCH_CHARS), r("d", 0)], |_| false);
        let cursors: Vec<Option<&str>> = p.iter().map(|p| p.cursor.as_deref()).collect();
        assert_eq!(cursors, [Some("a"), None, Some("b"), None, None, Some("c"), Some("d")]);
        assert!(p[0].text.starts_with("[2026-12-10] ă") && p[2].text.starts_with("[2026-12-10, continued] ăă"));
        assert!(p.iter().all(|p| p.len <= BATCH_CHARS + 40));
    }

    #[test]
    fn dream_waits_longer_after_every_failure() {
        assert_eq!([1, 2, 3, 4, 5, 9].map(|n| pause_after(n) / MINUTE), [30, 60, 120, 240, 360, 360]);
        let day = 24 * 60 * MINUTE;
        let now = 1_000 * day;
        assert!(DreamState::default().due(day, now));
        assert!(!DreamState { last_ok_ms: now - day / 2, ..Default::default() }.due(day, now));
        assert!(DreamState { last_ok_ms: now - day, ..Default::default() }.due(day, now));
        let failed = DreamState { last_ok_ms: now - day / 2, failures: 1, next_ms: now + 1, ..Default::default() };
        assert!(!failed.due(day, now) && failed.due(day, now + 1));
        // A backlog goes on before the day is over.
        assert!(DreamState { last_ok_ms: now - 60 * MINUTE, next_ms: now, ..Default::default() }.due(day, now));
        assert!(DreamState { next_ms: now + 90 * day, failures: 1, ..Default::default() }.due(day, now), "the clock was set back");
    }
}
