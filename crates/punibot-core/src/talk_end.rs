//! Reading what was said so far: is the speaker done, or only thinking?
//!
//! A pause alone does not tell. "Mai mình muốn đi …" with a second of silence
//! is not finished, "Mấy giờ rồi?" is. While somebody talks, PUNI transcribes
//! at each pause and looks at how the words end ([`ending`]): a finished
//! question is answered soon, a sentence that hangs on "và", "thì", "để" …
//! waits for its rest. Also here: the call "Hey PUNI" in a transcript
//! ([`after_call`]), saying goodbye ([`is_goodbye`]) and stopping ([`is_stop`]).

/// How the words so far end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// A whole sentence.
    Done,
    /// It could be whole.
    Unsure,
    /// Something has to follow.
    Open,
}

/// Lowercase words without punctuation; Vietnamese marks stay.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).map(str::to_string).collect()
}

/// How many words of the longest of these phrases stand at the end (0: none).
fn match_len(words: &[String], phrases: &[&str]) -> usize {
    let fits = |p: &&str| {
        let p: Vec<&str> = p.split(' ').collect();
        (words.len() >= p.len() && words[words.len() - p.len()..].iter().zip(&p).all(|(a, b)| a == b)).then_some(p.len())
    };
    phrases.iter().filter_map(fits).max().unwrap_or(0)
}

/// After these something has to come, whatever the punctuation says
/// (speech recognizers put a full stop after every pause).
const OPEN: &[&str] = &[
    // Vietnamese: connectives, prepositions, half-said requests.
    "và", "với", "hoặc", "nhưng", "nhưng mà", "thì", "là", "vì", "bởi vì", "tại vì", "cho nên", "để", "của", "từ", "trong", "ngoài ra", "nếu", "nếu như", "trong khi", "sau khi", "trước khi", "mỗi khi",
    "sau đó", "tiếp theo", "ví dụ", "ví dụ như", "chẳng hạn", "chẳng hạn như", "tức là", "nghĩa là", "kiểu", "kiểu như", "như là", "giống như", "rằng", "cái", "những", "các", "mỗi", "đang", "sẽ", "đã", "bị", "rất", "quá là",
    "khoảng", "về việc", "liên quan đến", "cho mình", "cho tôi", "cho em", "cho anh", "giúp mình", "giúp tôi", "giúp em", "giúp anh", "muốn", "muốn đi", "muốn hỏi", "định", "định đi", "bạn có thể", "có thể", "làm sao để",
    "hãy", "thứ nhất", "thứ hai", "một là", "hai là", "không chỉ", "mà còn", "dù", "mặc dù", "tuy", "tuy nhiên", "hay là", "bao gồm", "tên là", "gọi là", "ở", "tại", "đến khi", "cũng như", 
    // English.
    "and", "or", "but", "because", "so that", "if", "when", "while", "the", "a", "an", "to", "of", "for", "from", "which", "who", "my", "your", "their", "our", "this is", "is", "are", "was", "were", "am", "will", "would", "could", "should",
    "can you", "could you", "i want", "i want to", "i need", "i need to", "such as", "for example", "between", "as", "than", "into", "let's", "please tell me",
];

/// These hang as often as not ("mua thêm", "thứ mấy", "turn it on").
const MAYBE: &[&str] = &[
    "mấy", "số", "vào", "thêm", "còn", "lúc", "cần", "theo", "do", "bằng", "nên", "khi", "như", "một", "gồm", "tầm", "in", "on", "at", "by", "about", "like", "so", "also", "then", "that", "with", "his", "her",
];

/// Thinking aloud.
const FILLERS: &[&str] = &["ờ", "ờm", "ừm", "à ừm", "ơ", "ừ thì", "um", "uh", "umm", "uhm", "hmm", "hm", "er", "erm", "well", "you know", "kiểu là", "cái gì nhỉ", "gì nhỉ", "để xem", "để mình nghĩ", "let me think", "let me see"];

/// A sentence that ends like this is whole.
const CLOSED: &[&str] = &[
    "không", "chưa", "nhé", "nha", "nhỉ", "ạ", "đi", "với nhé", "gì", "nào", "đâu", "sao", "thế nào", "như thế nào", "bao nhiêu", "mấy giờ", "mấy giờ rồi", "thứ mấy", "ngày mấy", "số mấy", "tầng mấy", "lớp mấy", "có nên không", "rồi", "xong", "hả", "à", "vậy", "thế", "đấy", "đó", "này", "kia", "luôn", "được không", "giúp mình với", "giúp tôi với",
    "cảm ơn", "cảm ơn bạn", "hết", "thôi", "ngay", "please", "thanks", "thank you", "now", "today", "tomorrow", "it", "me", "ok", "okay", "yes", "no", "right",
];

/// Short answers that are whole by themselves.
const ANSWERS: &[&str] = &[
    "có", "không", "ừ", "ừa", "ờ được", "được", "đúng", "đúng rồi", "rồi", "sai", "tiếp", "tiếp đi", "tiếp tục", "ok", "okay", "oke", "ô kê", "vâng", "dạ", "dạ vâng", "đồng ý", "thôi", "dừng", "dừng lại", "xong", "yes", "no", "yeah", "nope", "stop", "continue", "go on", "sure", "chào", "xin chào", "hello", "hi",
];

pub fn ending(text: &str) -> Ending {
    let t = text.trim();
    let w = words(t);
    if w.is_empty() {
        return Ending::Open;
    }
    let all = w.join(" ");
    if ANSWERS.contains(&all.as_str()) {
        return Ending::Done;
    }
    if t.ends_with('?') || t.ends_with('\u{ff1f}') {
        return if match_len(&w, FILLERS) > 0 { Ending::Open } else { Ending::Done };
    }
    // The longer phrase decides: "với" hangs, "giúp mình với" does not.
    let closed = match_len(&w, CLOSED);
    if match_len(&w, FILLERS) > 0 || match_len(&w, OPEN) > closed {
        return Ending::Open;
    }
    if t.ends_with("...") || t.ends_with('\u{2026}') || t.ends_with(',') || t.ends_with('-') || t.ends_with('\u{2013}') || t.ends_with(':') {
        return Ending::Open;
    }
    if match_len(&w, MAYBE) > closed {
        return Ending::Unsure;
    }
    if closed > 0 {
        return Ending::Done;
    }
    // One or two words are rarely all somebody has to say.
    if w.len() < 3 {
        return Ending::Unsure;
    }
    if t.ends_with(['.', '!', '\u{3002}', '\u{ff01}']) {
        Ending::Done
    } else {
        Ending::Unsure
    }
}

/// Puts together what was transcribed between pauses: a piece that hangs loses
/// the full stop the recognizer gave it, and the next goes on in lowercase.
pub fn join(parts: &[String]) -> String {
    let mut out = String::new();
    for p in parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        if out.is_empty() {
            out.push_str(p);
            continue;
        }
        if ending(&out) == Ending::Open {
            out.truncate(out.trim_end_matches(['.', '\u{2026}', ' ', '-']).len());
            out.push(' ');
            let mut c = p.chars();
            let first = c.next().unwrap_or_default();
            // A name or "I" keeps its capital: only a word whose rest is small is lowered.
            let word = p.split_whitespace().next().unwrap_or("");
            if word.chars().skip(1).all(char::is_lowercase) && word != "I" {
                out.extend(first.to_lowercase());
            } else {
                out.push(first);
            }
            out.push_str(c.as_str());
        } else {
            out.push(' ');
            out.push_str(p);
        }
    }
    out
}

/// Vietnamese marks off, for comparing how words sound (lowercase letters only).
pub(crate) fn plain(word: &str) -> String {
    word.chars()
        .map(|c| match c {
            'à' | 'á' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ằ' | 'ắ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ầ' | 'ấ' | 'ẩ' | 'ẫ' | 'ậ' => 'a',
            'è' | 'é' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ề' | 'ế' | 'ể' | 'ễ' | 'ệ' => 'e',
            'ì' | 'í' | 'ỉ' | 'ĩ' | 'ị' => 'i',
            'ò' | 'ó' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ồ' | 'ố' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ờ' | 'ớ' | 'ở' | 'ỡ' | 'ợ' => 'o',
            'ù' | 'ú' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ừ' | 'ứ' | 'ử' | 'ữ' | 'ự' => 'u',
            'ỳ' | 'ý' | 'ỷ' | 'ỹ' | 'ỵ' => 'y',
            'đ' => 'd',
            c => c,
        })
        .collect()
}

/// How many letters have to change to make one word of the other.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let change = before + (ca != *cb) as usize;
            before = row[j + 1];
            row[j + 1] = change.min(before + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// When the text begins with "Hey PUNI" (as recognizers may spell it): what
/// comes after it, perhaps nothing.
pub fn after_call(text: &str) -> Option<&str> {
    const HEY: &[&str] = &["hey", "hay", "hei", "he", "hi", "ey", "e", "heey"];
    const PUNI: &[&str] = &["puni", "puny", "pooni", "pooney", "puney", "punie", "punny", "buni", "phuni", "punii", "pruni", "puli", "puri", "tuni", "bunny", "pony", "poony"];
    // Words with where they end in the text.
    let mut spans: Vec<(String, usize)> = Vec::new();
    let mut word = String::new();
    for (i, c) in text.char_indices() {
        if c.is_alphanumeric() {
            word.extend(c.to_lowercase());
        } else if !word.is_empty() {
            spans.push((plain(&std::mem::take(&mut word)), i));
        }
        if spans.len() >= 3 {
            break;
        }
    }
    if !word.is_empty() && spans.len() < 3 {
        spans.push((plain(&word), text.len()));
    }
    let get = |i: usize| spans.get(i).map(|(w, _)| w.as_str()).unwrap_or("");
    let name_at = |i: usize| -> Option<usize> {
        if PUNI.contains(&get(i)) {
            return Some(spans[i].1);
        }
        // "Pu Ni", "Phú Ni"
        (matches!(get(i), "pu" | "poo" | "bu" | "phu" | "pun") && matches!(get(i + 1), "ni" | "ny" | "nee" | "li" | "y" | "i")).then(|| spans[i + 1].1)
    };
    let named = if HEY.contains(&get(0)) { name_at(1) } else { name_at(0) };
    // "Hai Pô Ni", "Haypunny": something that reads much the same.
    let alike = || {
        let mut best: Option<(usize, usize)> = None;
        let mut letters = String::new();
        for (w, end) in &spans {
            letters.push_str(w);
            let d = ["heypuni", "haypuni", "haipuni"].iter().map(|c| distance(&letters, c)).min().unwrap_or(9);
            if d <= 2 && best.is_none_or(|(b, _)| d < b) {
                best = Some((d, *end));
            }
        }
        best.map(|(_, end)| end)
    };
    let end = named.or_else(alike)?;
    Some(text[end..].trim_start_matches(|c: char| !c.is_alphanumeric()))
}

/// Little words around a goodbye or a stop that change nothing.
const SOFT: &[&str] = &["nhé", "nha", "nhá", "ạ", "puni", "pu", "ni", "bạn", "em", "cậu", "rồi", "ok", "okay", "oke", "dạ", "thế", "vậy", "à", "ừ", "ừm", "nhen", "hen", "nghen", "nhiều", "lắm", "mình", "tớ", "chị"];

/// The words of what was said without the call ("Hey PUNI, …") and the little words.
fn plain_words(text: &str) -> Vec<String> {
    let text = after_call(text).filter(|r| !r.is_empty()).unwrap_or(text);
    words(text).into_iter().filter(|w| !SOFT.contains(&w.as_str())).collect()
}

/// "Dừng lại", "im đi", "stop": stop talking at once, nothing to answer.
pub fn is_stop(text: &str) -> bool {
    matches!(
        plain_words(text).join(" ").as_str(),
        "dừng" | "dừng lại" | "dừng nói" | "dừng nói đi" | "im lặng" | "im đi" | "im" | "ngừng" | "ngừng lại" | "ngừng nói" | "stop" | "stop talking" | "be quiet" | "shut up" | "cancel" | "hủy" | "huỷ" | "bỏ qua" | "bỏ qua đi"
    )
}

/// Goodbyes said with the whole sentence: "thôi, cảm ơn", "không cần nữa".
const WHOLE: &[&str] = &[
    "thôi", "thôi cảm ơn", "cảm ơn thôi", "thôi không cần", "thôi không cần đâu", "không cần", "không cần đâu", "không cần nữa", "thôi không cần nữa",
    "không có gì", "không có gì đâu", "không có gì nữa", "hết", "hết rồi", "thế thôi", "vậy thôi", "chỉ thế thôi", "chỉ vậy thôi", "xong", "xong rồi",
    "nghỉ đi", "đi nghỉ đi", "nghỉ thôi", "that's all", "that's it", "never mind", "nothing", "no", "no thanks", "nope", "all good", "i'm good", "i'm done", "done",
];

/// Goodbyes that may stand at the start or the end of what was said.
const PARTING: &[&str] = &[
    "tạm biệt", "bái bai", "bai bai", "bái bái", "bai", "bye", "bye bye", "goodbye", "good bye", "good night", "goodnight", "see you", "see you later", "see you soon", "see ya",
    "hẹn gặp lại", "hẹn gặp lại sau", "hẹn mai gặp lại", "hẹn gặp lại mai", "hẹn mai nói tiếp", "mai nói tiếp", "chúc ngủ ngon", "ngủ ngon", "đi ngủ đây", "mình đi ngủ đây", "đi đây", "mình đi đây",
    "hết chuyện rồi", "nói chuyện sau", "nói sau nhé", "nói sau", "talk later", "talk to you later", "catch you later",
];

/// The user ends the conversation: "tạm biệt", "thôi cảm ơn nhé", "cảm ơn PUNI,
/// hẹn mai gặp lại", "chúc ngủ ngon". PUNI still answers, then stops listening.
/// [`is_stop`] is the other kind: stop now, without a word.
pub fn is_goodbye(text: &str) -> bool {
    let w = plain_words(text);
    if w.is_empty() {
        return false;
    }
    if WHOLE.contains(&w.join(" ").as_str()) {
        return true;
    }
    // "cảm ơn, tạm biệt", "that's all, thanks": thanks around a goodbye are part of it.
    let thanks = ["cảm ơn", "cám ơn", "thank you", "thanks"];
    let mut rest: &[String] = &w;
    loop {
        let before = rest.len();
        for t in thanks {
            let n = t.split(' ').count();
            if rest.len() > n && rest[..n].join(" ") == t {
                rest = &rest[n..];
            }
            if rest.len() > n && rest[rest.len() - n..].join(" ") == t {
                rest = &rest[..rest.len() - n];
            }
        }
        if rest.first().is_some_and(|f| f == "thôi" || f == "vậy" || f == "thế") && rest.len() > 1 {
            rest = &rest[1..];
        }
        if rest.len() == before {
            break;
        }
    }
    if WHOLE.contains(&rest.join(" ").as_str()) {
        return true;
    }
    let at_start = PARTING.iter().any(|p| {
        let p: Vec<&str> = p.split(' ').collect();
        rest.len() >= p.len() && rest[..p.len()].iter().zip(&p).all(|(a, b)| a == b)
    });
    // A goodbye at the end of a longer request ("…rồi chúc mình ngủ ngon") counts too:
    // the request is answered, then the talk ends.
    at_start && rest.len() <= 8 || match_len(&w, PARTING) > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_sentences_are_done() {
        for t in [
            "Mấy giờ rồi?",
            "Hôm nay thời tiết thế nào?",
            "Mở nhạc đi.",
            "Nhắc mình gọi cho mẹ lúc tám giờ tối nhé.",
            "Viết cho mình một bài thơ về mùa thu.",
            "Bạn kể chuyện cười được không",
            "Ok",
            "Đúng rồi.",
            "Không.",
            "What time is it?",
            "Open the calculator please",
            "Tóm tắt file này giúp mình với.",
            "Hôm nay là thứ mấy",
            "Hôm nay thứ mấy.",
        ] {
            assert_eq!(ending(t), Ending::Done, "{t}");
        }
    }

    #[test]
    fn hanging_sentences_wait() {
        for t in [
            "Mai mình muốn.",
            "Mình muốn đặt lịch họp với.",
            "Nhắc mình mua sữa, bánh mì và",
            "Nếu trời mưa thì.",
            "Ờm.",
            "Viết cho mình một cái.",
            "Bạn có thể...",
            "Cái file đó tên là.",
            "Mai mình muốn đi.",
            "Mình đang nghĩ là, ờ",
            "Send an email to",
            "I want to.",
            "Tìm giúp mình,",
            "",
        ] {
            assert_eq!(ending(t), Ending::Open, "{t}");
        }
        for t in ["Âm nhạc.", "Thời tiết Hà Nội", "Mình vừa đi làm", "Nhắc mình mua thêm", "Turn the light on"] {
            assert_eq!(ending(t), Ending::Unsure, "{t}");
        }
    }

    #[test]
    fn pieces_become_one_sentence() {
        let j = |p: &[&str]| join(&p.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(j(&["Mai mình muốn.", "Đi Đà Lạt với bạn bè."]), "Mai mình muốn đi Đà Lạt với bạn bè.");
        assert_eq!(j(&["Mấy giờ rồi?", "Với lại mở nhạc đi."]), "Mấy giờ rồi? Với lại mở nhạc đi.");
        assert_eq!(j(&["Gửi thư cho...", "PUNI nhé"]), "Gửi thư cho PUNI nhé");
        assert_eq!(j(&["", " Một. "]), "Một.");
    }

    #[test]
    fn the_call_is_cut_off() {
        assert_eq!(after_call("Hey PUNI!"), Some(""));
        assert_eq!(after_call("Hey Puni, mở nhạc đi."), Some("mở nhạc đi."));
        assert_eq!(after_call("Hây Pu Ni ơi hôm nay thế nào"), Some("ơi hôm nay thế nào"));
        assert_eq!(after_call("Hay phu ni"), Some(""));
        assert_eq!(after_call("Hey, Pu-ni. What time is it?"), Some("What time is it?"));
        assert_eq!(after_call("Puni, mấy giờ"), Some("mấy giờ"));
        assert_eq!(after_call("Hai pô ni, mở đèn"), Some("mở đèn"));
        assert_eq!(after_call("Haypuni mở đèn"), Some("mở đèn"));
        for other in ["Hay là mình đi ăn", "Hey bạn ơi", "Hai người đang nói chuyện", "Hey you need to see this", "Hôm qua mình đi chơi"] {
            assert_eq!(after_call(other), None, "{other}");
        }
        assert_eq!(after_call("Hay quá đi"), None);
        assert_eq!(after_call("Hôm nay thế nào"), None);
        assert_eq!(after_call(""), None);
    }

    #[test]
    fn goodbyes_end_the_talk() {
        for t in [
            "Thôi nhé.",
            "Thôi, cảm ơn bạn!",
            "Tạm biệt PUNI.",
            "Không cần nữa",
            "Bye bye",
            "Không có gì đâu",
            "Ok cảm ơn PUNI nhé, tạm biệt!",
            "Cảm ơn nhiều nha, hẹn mai gặp lại.",
            "Tạm biệt nhé, mai nói tiếp.",
            "Thôi tạm biệt nha",
            "Chúc ngủ ngon PUNI",
            "Kể chuyện cổ tích rồi chúc mình ngủ ngon nhé",
            "Thanks, see you later!",
            "Good night.",
            "That's all, thanks.",
            "Mình đi ngủ đây, bye",
        ] {
            assert!(is_goodbye(t), "{t}");
            assert!(!is_stop(t), "{t}");
        }
        for t in ["Thôi mở nhạc đi", "Dừng nhạc lại giúp mình", "Cảm ơn, còn bài kia thì sao?", "Hey PUNI", "Không", "", "Tạm biệt là gì trong tiếng Anh, giải thích kỹ cho mình về nguồn gốc của từ đó nhé", "Hôm nay thời tiết thế nào"] {
            assert!(!is_goodbye(t), "{t}");
        }
        for t in ["Hey PUNI, dừng lại.", "Stop.", "Im đi", "Dừng lại nhé PUNI", "Huỷ"] {
            assert!(is_stop(t), "{t}");
            assert!(!is_goodbye(t), "{t}");
        }
        assert!(!is_stop("Dừng nhạc lại giúp mình"));
    }
}
