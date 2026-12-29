//! Requests that need not be sent. Many providers count requests, and a turn
//! asks once more after every round of tools; here stands what code can tell
//! without that: that a reply was the last one although it holds calls, and
//! which tools a chat needs from its first message on.

use serde_json::Value;

use crate::coding::claims;
use crate::session_search::fold;

/// Shorter words next to a finished list only lead up to the report ("Xong hết,
/// mình đánh dấu danh sách.").
const WHOLE_ANSWER: usize = 200;

/// Whether a reply with calls ends the turn once those have succeeded: its words
/// are the whole answer and the calls only keep notes. To ask the model again would bring "Xong." at the price of the whole
/// conversation. In doubt it is asked, for a turn that ends too early loses
/// work. So a note for the memory ends it only when to remember was all that was
/// asked for: in the middle of work a model writes down what it has found, with
/// many words, and goes on.
///
/// `asked`: what the user wrote, empty when the turn has more to do than that.
pub fn beside(text: &str, asked: &str, calls: &[(&str, &Value)]) -> bool {
    let text = text.trim();
    let n = text.chars().count();
    if n == 0 || calls.is_empty() || text.ends_with([':', '…']) || text.ends_with("...") || claims::announced(text, true).is_some() {
        return false;
    }
    let done = |args: &Value| crate::coding::todo::parse(args).is_ok_and(|items| !items.is_empty() && items.iter().all(|t| t.status == "completed"));
    let notes = calls.iter().all(|(name, args)| match *name {
        "todo_write" => done(args),
        "memory" => keeps(args),
        _ => false,
    });
    let listed = calls.iter().any(|(name, _)| *name == "todo_write");
    notes && if listed { n >= WHOLE_ANSWER } else { only_to_remember(asked) }
}

/// Whether an answer may say that something is still to come, waits for the user
/// or was not done: then the app ticks nothing off by itself. Every "no" and
/// "not" counts, except those that are good news, and an answer that does not say
/// in words known here that something is done counts too (another language). A
/// word too many only costs the reminder.
pub fn leaves_something(answer: &str) -> bool {
    let answer = answer.to_lowercase().replace('\u{2019}', "'");
    // A question waits for the user, wherever it stands.
    if answer.split_whitespace().any(|w| !w.contains("://") && w.trim_end_matches(['"', '\'', ')', '*', '_', '”']).ends_with('?')) {
        return true;
    }
    let t = format!(" {} ", answer.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "));
    const GOOD: &[&str] = &[
        "0 failed", "no failures", "no failed", "0 failures", "no errors", "without errors", "0 lỗi", "không lỗi", "không có lỗi", "không còn lỗi", "không ảnh hưởng", "let me know if you need anything else", "let me know if you have any questions", "nếu cần gì thêm", "nếu bạn cần gì thêm",
    ];
    let t = GOOD.iter().fold(t, |t, w| t.replace(&format!(" {w} "), " "));
    const OPEN: &[&str] = &[
        "không", "chưa", "chờ", "đợi", "còn lại", "còn thiếu", "đang chạy", "bỏ qua", "tạm dừng", "lần sau", "cần bạn", "bạn cần", "bạn tự", "bạn chạy", "để bạn", "bước tiếp theo", "thất bại", "bị lỗi", "báo lỗi", "gặp lỗi", "vẫn lỗi", "còn lỗi", "hỏng", "not", "no", "never", "without", "cannot", "waiting", "wait for",
        "pending", "remaining", "still", "unable", "skipped", "running", "todo", "next step", "need you", "you need", "fail", "failed", "fails", "failing", "failure", "broken",
        "xác nhận", "duyệt", "đồng ý", "gửi mình", "gửi tôi", "cho mình", "cho tôi", "để mình", "để tôi", "để sau", "khi bạn", "khi nào", "nếu", "sẽ", "vẫn", "tiếp tục", "sắp", "confirm", "approve", "let me know", "when you", "once you", "if you", "before i", "i'll", "we'll", "will", "i need", "need your", "please", "later", "next", "continue",
    ];
    const DONE: &[&str] = &["đã", "xong", "hoàn tất", "hoàn thành", "done", "finished", "complete", "completed", "fixed", "added", "updated", "created", "removed", "changed", "wrote", "written", "built", "works", "pass", "passes", "passed"];
    let has = |list: &[&str]| list.iter().any(|w| t.contains(&format!(" {w} ")));
    !has(DONE) || has(OPEN) || t.split(' ').any(|w| w.ends_with("n't"))
}

/// A call of `memory` that changes something, not one that reads.
fn keeps(args: &Value) -> bool {
    let vault = args.get("target").and_then(Value::as_str) == Some("vault");
    if vault { matches!(args.get("action").and_then(Value::as_str), Some("archive" | "supersede" | "remove")) } else { args.get("operations").and_then(Value::as_array).is_some_and(|o| !o.is_empty()) }
}

/// "Nhớ là tôi dị ứng tôm": remembering is all that was asked for. One plain
/// statement; whatever may ask for more ("… nhắc trước 3 ngày") speaks against it.
fn only_to_remember(asked: &str) -> bool {
    let t = asked.trim().trim_end_matches(['.', '!', ' ']).to_lowercase();
    let t = t.strip_prefix("please ").or(t.strip_prefix("hãy ")).unwrap_or(&t);
    let begins = ["nhớ là ", "nhớ rằng ", "ghi nhớ là ", "ghi nhớ rằng ", "remember that ", "remember i ", "remember my ", "remember we ", "keep in mind that ", "keep in mind i ", "keep in mind we "].iter().any(|b| t.starts_with(b));
    let more = t.contains(['.', ',', ';', ':', '?', '\n', '(', '-', '–']);
    const ASKS: &[&str] = &[
        "và", "rồi", "xong", "sau đó", "đồng thời", "giúp", "nhưng", "để", "nhắc", "báo", "gợi ý", "tìm", "đặt", "gọi", "gửi", "viết", "tạo", "xem", "mở", "chạy", "sửa", "kiểm tra", "cho tôi", "cho mình", "cho anh", "cho em", "and", "then", "but", "so", "when", "also", "tell", "suggest", "wake", "remind", "find", "write", "make", "run", "fix", "please",
    ];
    let words = format!(" {t} ");
    begins && !more && !ASKS.iter().any(|w| words.contains(&format!(" {w} "))) && asked_for(asked).is_empty() && t.chars().count() <= 160
}

/// Held-back tools (`tools::offer`) the first message of a chat plainly asks
/// for: offered at once they spare the search for them. Later in a chat the list
/// stays as it is, for the provider would read the whole chat anew.
///
/// With accents the words are compared with theirs ("viết về một chuyến đi" asks
/// for no picture, though it reads like "vẽ một" without them).
pub fn asked_for(text: &str) -> Vec<&'static str> {
    let text = crate::workspaces::composed(text).to_lowercase();
    let plain = fold(&text) == text;
    let t = format!(" {} ", text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "));
    let has = |list: &[&str]| list.iter().any(|w| t.contains(&format!(" {} ", if plain { fold(w) } else { w.to_string() })));
    let mut out = Vec::new();
    if has(&[
        "nhắc tôi", "nhắc mình", "nhắc em", "nhắc anh", "nhắc nhở", "nhắc việc", "hẹn giờ", "đặt lịch", "báo thức", "lên lịch nhắc", "mỗi ngày lúc", "mỗi sáng", "mỗi tối", "hằng ngày", "hàng ngày", "hằng tuần", "hàng tuần", "mỗi giờ", "mỗi tuần",
        "remind me", "reminder", "every day", "every morning", "every evening", "every hour", "every week", "every monday", "set an alarm",
    ]) {
        out.push("cron");
    }
    if has(&[
        "vẽ ảnh", "vẽ hình", "vẽ tranh", "vẽ logo", "vẽ cho", "vẽ một", "vẽ giúp", "tạo ảnh", "tạo hình ảnh", "tạo logo", "thiết kế logo", "sửa ảnh", "ghép ảnh", "draw me", "draw a", "draw an", "generate an image", "make a picture", "create an image", "edit this image", "edit this photo",
    ]) && !has(&["biểu đồ", "sơ đồ", "chart", "diagram", "plot"])
    {
        out.push("generate_image");
    }
    if has(&["chat trước", "cuộc trò chuyện trước", "đoạn chat cũ", "chat cũ", "lần trước mình nói", "lần trước tôi nói", "hôm trước mình nói", "hôm trước tôi nói", "previous chat", "earlier chat", "last chat"]) {
        out.push("search_sessions");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_answer_with_notes_beside_it_is_the_last_one() {
        let done = json!({ "todos": [{ "content": "Sửa", "status": "completed" }, { "content": "Thử", "status": "completed" }] });
        let open = json!({ "todos": [{ "content": "Sửa", "status": "completed" }, { "content": "Thử", "status": "in_progress" }] });
        let keep = json!({ "target": "user", "operations": [{ "action": "add", "content": "Thích cà phê đen" }] });
        let read = json!({ "target": "memory" });
        let report: &str = &("Đã sửa lỗi đăng nhập trong login.ts:42 và chạy lại bài kiểm thử, tất cả đều qua. ".to_string() + &"Nút giờ gửi đúng biểu mẫu, trang mở lại được sau khi tải lại. ".repeat(3));
        let long = "Chào Nam! ".to_string() + &"Hôm nay trời nắng, nhiệt độ khoảng ba mươi độ. ".repeat(6);
        let ask = "sửa lỗi đăng nhập";
        for (text, asked, calls, want) in [
            (report, ask, vec![("todo_write", &done)], true),
            (report, ask, vec![("todo_write", &done), ("memory", &keep)], true),
            (report, ask, vec![("todo_write", &open)], false),
            (report, ask, vec![("todo_write", &done), ("exec", &read)], false),
            ("Tất cả các phần đã xong và kiểm thử đều qua, mình đánh dấu danh sách.", ask, vec![("todo_write", &done)], false),
            ("", ask, vec![("todo_write", &done)], false),
            ("Chào Nam!", "mình là Nam, hôm nay trời thế nào?", vec![("memory", &keep)], false),
            (&long, "mình là Nam, hôm nay trời thế nào?", vec![("memory", &keep)], false),
            ("Đã nhớ, anh thích cà phê đen.", "nhớ là anh thích cà phê đen nhé", vec![("memory", &keep)], true),
            ("Đã nhớ.", "nhớ là anh thích cà phê đen rồi tìm quán gần đây", vec![("memory", &keep)], false),
            ("Đã nhớ.", "nhớ là tôi dị ứng tôm và gợi ý thực đơn tối nay", vec![("memory", &keep)], false),
            ("Noted.", "Keep in mind we use tabs. Refactor utils.rs to iterators.", vec![("memory", &keep)], false),
            ("Đã nhớ.", "Nhớ là tôi dị ứng tôm.", vec![("memory", &keep)], true),
            ("Đã nhớ.", "Nhớ là tôi dị ứng tôm.", vec![("todo_write", &done), ("memory", &keep)], false),
            ("Đã nhớ.", "Nhớ nhắc tôi uống thuốc lúc 8h tối", vec![("memory", &keep)], false),
            ("Noted.", "remember to remind me to call mum at 5", vec![("memory", &keep)], false),
            ("Mình ghi nhớ và đặt nhắc trước 3 ngày.", "nhớ là ngày 20 nộp thuế nhắc trước 3 ngày", vec![("memory", &keep)], false),
            ("Đã nhớ.", "nhớ là tôi dị ứng tôm gợi ý món tối nay đi", vec![("memory", &keep)], false),
            ("Noted.", "Please remember that we use tabs", vec![("memory", &keep)], true),
            ("Để mình ghi lại rồi tìm quán cho anh:", "nhớ là anh thích cà phê đen", vec![("memory", &keep)], false),
            (&long, ask, vec![("memory", &read)], false),
            (&long, ask, vec![], false),
        ] {
            assert_eq!(beside(text, asked, &calls), want, "{text} | {asked} | {calls:?}");
        }
    }

    #[test]
    fn an_answer_may_say_that_something_is_open() {
        for t in ["Deploy failed: the token has expired.", "Deploy bị lỗi 403: token hết hạn.", "A xong. B chờ bạn cắm máy in.", "Phần 3 mình chưa làm.", "The build is still running, I'll report back.", "Step B couldn't be done.", "Step B couldn’t be done.", "I haven't run the tests because Node is missing.", "The tests were not run.", "2 tests fail after the change.", "Mình không chạy kiểm thử vì máy thiếu Node.", "Đã sửa xong. Không deploy được vì token hết hạn.", "Có chạy trên máy chủ thật không? Trả lời \"có\" là mình chạy."] {
            assert!(leaves_something(t), "{t}");
        }
        // What waits for the user, or is said in another language.
        for t in [
            "Đã soạn xong email. Bạn xem lại rồi xác nhận để mình gửi nhé.",
            "Đã dựng xong bản phát hành. Gửi mình token để mình đưa lên máy chủ.",
            "The draft is done, see mail.md. Confirm and I'll send it.",
            "Everything is built. I need your API key to deploy.",
            "The release is built. Let me know when you want me to deploy it.",
            "Bước 1 xong. Bước 2 để sau.",
            "Fixed. The server no longer starts after the change.",
            "Đã sửa, kết quả không đổi: máy chủ vẫn trả 403.",
            "第二步还没做，需要你提供密码。",
        ] {
            assert!(leaves_something(t), "{t}");
        }
        for t in ["Đã làm xong cả hai việc. Nếu cần gì thêm cứ nói nhé.", "Both steps are done.", "Đã sửa cả hai chỗ, kiểm thử đều qua.", "Đã sửa lỗi đăng nhập.", "12 passed, 0 failed.", "Đã sửa xong, không còn lỗi nào."] {
            assert!(!leaves_something(t), "{t}");
        }
    }

    #[test]
    fn the_first_message_says_which_tools_it_needs() {
        for (text, want) in [
            ("nhắc tôi uống nước lúc 8h", vec!["cron"]),
            ("Mỗi sáng gửi mình tin thời tiết", vec!["cron"]),
            ("vẽ một con mèo đội mũ", vec!["generate_image"]),
            ("vẽ cho mình biểu đồ doanh thu", vec![]),
            ("tìm lại chat trước về thuế", vec!["search_sessions"]),
            ("remind me to call mum", vec!["cron"]),
            ("sửa lỗi đăng nhập", vec![]),
            ("xin chào", vec![]),
            ("nhac toi uong nuoc luc 8h", vec!["cron"]),
            ("ve mot con meo", vec!["generate_image"]),
            ("viết bài về một chuyến đi", vec![]),
            ("gửi lời mời tôi soạn hôm qua", vec![]),
        ] {
            assert_eq!(asked_for(text), want, "{text}");
        }
    }
}
