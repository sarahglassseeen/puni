//! How answers are judged, mended and shown: what must be caught, and what has
//! to go through.

use super::*;
use crate::rules::parse;

fn rules(text: &str) -> Vec<Rule> {
    parse(text, "RULES.md")
}

fn mended(rule: &str, text: &str) -> String {
    let list = rules(rule);
    let once = mend(text, &list, "", Spot::Answer);
    assert_eq!(mend(&once, &list, "", Spot::Answer), once, "mending once is enough: {rule}");
    once
}

fn problems(rule: &str, asked: &str, text: &str) -> Vec<Kind> {
    broken(text, &rules(rule), asked, Spot::Answer).into_iter().map(|v| v.kind).collect()
}

/// What is left to say about an answer once it is mended.
fn left(rule: &str, asked: &str, text: &str) -> Vec<String> {
    judge(text, &rules(rule), asked, Spot::Answer).wrong.into_iter().map(|v| v.problem).collect()
}

fn forced_text(rule: &str, text: &str) -> Option<String> {
    forced(text, &rules(rule), "").text
}

/// Everything a filter lets out, cut into pieces of `n` characters.
fn through(rule: &str, asked: &str, text: &str, n: usize) -> (String, bool) {
    let Show::Through(mut f) = show(&rules(rule), asked, false) else { panic!("no filter for {rule}") };
    let mut out = String::new();
    let chars: Vec<char> = text.chars().collect();
    for c in chars.chunks(n) {
        out.push_str(&f.push(&c.iter().collect::<String>()));
    }
    out.push_str(&f.finish());
    (out, f.is_broken())
}

// ------------------------------------------------------------------ mending

/// "Never start with “Sure”": code takes the words away, and where that would
/// leave half a sentence the model writes it again.
#[test]
fn no_answer_begins_or_ends_with_what_must_not_be_there() {
    let rule = "## A\nNever start with \"Sure\", \"Certainly\" or \"Great question\".\nKhông mở đầu bằng \"Chào bạn\".";
    for (text, want) in [
        ("Sure! Here is the code you asked for, with a test for each of its functions and a note on how it is to be run on this computer.", "Here is the code you asked for, with a test for each of its functions and a note on how it is to be run on this computer."),
        ("Certainly, here is the code.", "Here is the code."),
        ("**Sure!** Here is the code.", "Here is the code."),
        ("Sure thing! Here is the code.", "Here is the code."),
        ("Great question! Sure, Rust is faster.", "Rust is faster."),
        ("Chào bạn!\n\nÁo này còn hàng.", "Áo này còn hàng."),
        ("Chào bạn, `gia.csv` có 3 dòng.", "`gia.csv` có 3 dòng."),
        ("Surely it works.", "Surely it works."),
        ("It works for sure.", "It works for sure."),
    ] {
        assert_eq!(mended(rule, text), want, "{text}");
        for n in [1, 7, 500] {
            assert_eq!(through(rule, "", text, n), (want.to_string(), false), "{text} in pieces of {n}");
        }
    }
    // Half a sentence: written again, and in the end the sentence goes.
    let half = "Sure we can do that for you in no time today. The file is ready.";
    assert_eq!(problems(rule, "", half), [Kind::Words]);
    assert!(through(rule, "", half, 9).1);
    assert_eq!(forced_text(rule, half).as_deref(), Some("The file is ready."));
    assert_eq!(forced_text(rule, "Chào bạn!"), None);
    let end = "## A\nDo not end with \"Let me know if you need anything else\".";
    assert_eq!(mended(end, "The file is ready. Let me know if you need anything else! 😊"), "The file is ready.");
    assert_eq!(mended(end, "Let me know if you need anything else, then I look into it."), "Let me know if you need anything else, then I look into it.");
}

#[test]
fn code_puts_right_what_it_can() {
    assert_eq!(mended("## A\nKhông dùng emoji.", "🎉 Xong rồi!"), "Xong rồi!");
    assert_eq!(mended("## A\nKhông dùng markdown.", "**Xong** rồi.\n\n- một"), "Xong rồi.\n\n• một");
    assert_eq!(mended("## A\nKết thúc mỗi câu trả lời bằng \"Trân trọng.\"", "Đã sửa 3 tệp."), "Đã sửa 3 tệp.\n\nTrân trọng.");
    assert_eq!(mended("## A\nKết thúc mỗi câu trả lời bằng \"Trân trọng.\"", "Đã sửa 3 tệp.\n\n**Trân trọng**"), "Đã sửa 3 tệp.\n\n**Trân trọng**");
    assert_eq!(mended("## A\nLuôn mở đầu bằng \"Dạ\".", "Mình đã sửa xong."), "Dạ, mình đã sửa xong.");
    assert_eq!(mended("## A\nLuôn mở đầu bằng \"Dạ\".", "Nguyễn Văn An đã gọi."), "Dạ, Nguyễn Văn An đã gọi.");
    assert_eq!(mended("## A\nLuôn mở đầu bằng \"Dạ\".", "Dạ, xong rồi ạ."), "Dạ, xong rồi ạ.");
    // JSON stays what it is.
    assert_eq!(mended("## A\nLuôn mở đầu bằng \"Dạ\".", "{\"ma\": 1}"), "Dạ\n\n{\"ma\": 1}");
    assert_eq!(mended("## A\nBắt buộc: \"Hotline: 1900 1234\"", "Xong."), "Xong.\n\nHotline: 1900 1234");
    assert_eq!(mended("## A\nChỉ trả về JSON.", "Đây là kết quả:\n```json\n{\"a\": 1}\n```\nBạn xem nhé."), "{\"a\": 1}");
    assert_eq!(mended("## A\nKhông xin lỗi.", "Xin lỗi vì sự bất tiện này. Tệp đã được sửa."), "Tệp đã được sửa.");
    assert_eq!(mended("## A\nKhông xin lỗi.", "Xin lỗi, tệp này đang trống nên chưa đọc được."), "Tệp này đang trống nên chưa đọc được.");
    assert_eq!(mended("## A\nNever use em dashes.", "Done — all tests pass."), "Done - all tests pass.");
    // Two closing lines stand one behind the other, and stay so.
    for two in ["## A\nKết thúc bằng \"Trân trọng.\"\n\n## B\nCuối câu trả lời luôn ghi \"Hotline: 1900\"", "## A\nKết thúc bằng \"Trân trọng.\"\n\n## B\nBắt buộc: \"Hotline: 1900\""] {
        let once = mended(two, "Xong.");
        assert_eq!(once, "Xong.\n\nTrân trọng.\n\nHotline: 1900");
        assert!(problems(two, "", &once).is_empty());
        assert_eq!(mended(two, "Xong.\n\nTrân trọng."), once);
    }
}

/// What stands beside a phrase in quotation marks says what to do: as words of every
/// answer the customer would read the instruction itself. To stop its words, where
/// they are few, does no harm.
#[test]
fn only_words_in_quotation_marks_are_put_into_answers() {
    crate::island::set_lang("en");
    let rule = "## A\nBắt buộc: \"Giá chưa gồm VAT\", ghi rõ số hoá đơn";
    assert_eq!(mended(rule, "Xong."), "Xong.\n\nGiá chưa gồm VAT");
    assert_eq!(mended("## A\nBắt buộc: \"Giá chưa gồm VAT\" và ghi rõ số hoá đơn", "Xong."), "Xong.\n\nGiá chưa gồm VAT");
    assert_eq!(mended("## A\nMở đầu: xưng em, \"Dạ\"", "Mình đã sửa xong."), "Dạ, mình đã sửa xong.");
    // The model is told the rest, and the page does not call the line held.
    assert!(crate::rules::prompt(&rules(rule)).contains("Bắt buộc: \"Giá chưa gồm VAT\", ghi rõ số hoá đơn"));
    for line in ["Bắt buộc: \"Giá chưa gồm VAT\", ghi rõ số hoá đơn", "- **Bắt buộc:** \"Giá chưa gồm VAT\", ghi rõ số hoá đơn", "Cấm: \"cam kết lãi\", hứa giao nhanh", "- **Cấm:** \"cam kết lãi\" và hứa giao nhanh"] {
        let l = rules(&format!("## A\n{line}")).remove(0).readings();
        assert!(l.len() == 1 && l[0].reading == crate::rules::Reading::Partly && l[0].items.len() == 1 + usize::from(line.contains("lãi\", hứa")) && !l[0].hint.is_empty(), "{line}: {l:?}");
    }
    let ban = "## A\nCấm: \"rẻ nhất\", tốt nhất, số một";
    assert_eq!((problems(ban, "", "Mẫu này tốt nhất khu vực ạ.").len(), problems(ban, "", "Mẫu này bán chạy ạ.").len()), (1, 0));
    assert!(crate::rules::prompt(&rules(ban)).contains("Cấm: \"rẻ nhất\", tốt nhất, số một"));
    // Half of an instruction is what honest answers say.
    let shop = "## A\nCấm: \"rẻ nhất\", hứa tặng quà và giảm giá";
    assert_eq!((problems(shop, "Có giảm giá không?", "Dạ hiện bên em chưa giảm giá ạ.").len(), problems(shop, "", "Mẫu này rẻ nhất ạ.").len()), (0, 1));
    // Nobody is told to put an instruction in quotation marks.
    let hint = |line: &str| rules(&format!("## A\n{line}")).remove(0).readings().remove(0).hint;
    for line in [rule.trim_start_matches("## A\n"), "Mở đầu: \"Dạ\", rồi hỏi nhu cầu", "Kết thúc: \"Trân trọng.\", ký tên shop"] {
        assert!(hint(line).contains("told to the AI as an instruction: only words that have to stand in every answer"), "{line}: {}", hint(line));
        assert!(crate::rules::lint(&format!("## A\n{line}")).iter().any(|w| w.contains("as an instruction")), "{line}");
    }
    assert!(hint("Cấm: \"rẻ nhất\", tốt nhất").contains("stops only the very words “tốt nhất”") && crate::rules::lint(ban).is_empty());
    assert!(!hint("Cấm: \"rẻ nhất\", hứa giao hàng nhanh hơn mọi nơi khác").contains("stops only"));
    // Every phrase of a list stays one.
    for (line, want, told) in [
        ("Cấm: \"cam kết lãi\", hứa giao nhanh", &["cam kết lãi", "hứa giao nhanh"][..], 1),
        ("Cấm: \"rẻ nhất\", tốt nhất, số một.", &["rẻ nhất", "tốt nhất", "số một"], 2),
        ("Cấm: \"rẻ nhất\", hứa giao hàng nhanh hơn mọi nơi khác", &["rẻ nhất"], 1),
        ("Cấm: \"rẻ nhất\", hứa tặng quà và giảm giá", &["rẻ nhất"], 1),
        ("Cấm: \"cam kết lãi\" và hứa giao nhanh", &["cam kết lãi"], 1),
        ("Cấm: \"rẻ nhất\", tốt nhất (bị phạt)", &["rẻ nhất", "tốt nhất"], 1),
        ("Từ cấm: \"rẻ nhất\", tốt nhất và số một", &["rẻ nhất", "tốt nhất", "số một"], 0),
        ("Cấm: \"cam kết lãi\", “chỉ còn hôm nay”.", &["cam kết lãi", "chỉ còn hôm nay"], 0),
        ("Cấm: \"rẻ nhất\" hoặc \"hạ giá, xả hàng\" nhé", &["rẻ nhất", "hạ giá, xả hàng"], 0),
        ("Cấm: \"rẻ nhất\" (bị phạt, mất uy tín)", &["rẻ nhất"], 0),
        ("Cấm: \"rẻ nhất\", 'bảo đảm'", &["rẻ nhất", "bảo đảm"], 0),
        ("Cấm: \"—\", \"!!!\"", &["—", "!!!"], 0),
        ("Từ cấm: \"rẻ nhất\", bảo đảm", &["rẻ nhất", "bảo đảm"], 0),
        ("Từ cấm: rẻ nhất, bảo đảm", &["rẻ nhất", "bảo đảm"], 0),
    ] {
        let r = rules(&format!("## A\n{line}")).remove(0);
        assert_eq!((&r.forbidden[..], r.unread.len()), (&want.iter().map(|w| w.to_string()).collect::<Vec<_>>()[..], told), "{line}");
    }
}

#[test]
fn nobody_greets_twice() {
    let hello = "## A\nLuôn mở đầu bằng \"Xin chào!\".";
    assert_eq!(mended(hello, "Xin chào anh Nam! Áo này còn size M ạ."), "Xin chào anh Nam! Áo này còn size M ạ.");
    assert_eq!(mended(hello, "Chào anh Nam! Áo này còn size M ạ."), "Xin chào anh Nam! Áo này còn size M ạ.");
    assert_eq!(mended(hello, "Áo này còn size M ạ."), "Xin chào! Áo này còn size M ạ.");
    let shop = "## A\nLuôn mở đầu bằng \"Kính chào quý khách!\".";
    assert_eq!(mended(shop, "Chào anh Nam, áo này còn size M ạ."), "Kính chào quý khách! Áo này còn size M ạ.");
    assert_eq!(mended("## A\nLuôn mở đầu bằng \"Chào anh/chị\".", "Chào chị, áo này còn ạ."), "Chào chị, áo này còn ạ.");
    // "Dạ" is no greeting: it goes in front of one.
    assert_eq!(mended("## A\nLuôn mở đầu bằng \"Dạ\".", "Chào anh Nam! Áo này còn."), "Dạ, chào anh Nam! Áo này còn.");
    for (rule, text) in [(hello, "Xin chào anh Nam! Áo này còn."), (shop, "Kính chào quý khách, áo này còn.")] {
        assert!(left(rule, "", text).is_empty());
    }
}

#[test]
fn an_apology_goes_and_its_news_stays() {
    let mut wrong: Vec<String> = Vec::new();
    for rule in ["## A\nKhông xin lỗi.", "## A\nĐịnh dạng: thẳng thắn"] {
        for (with, without) in [
            ("Xin lỗi vì mình đã xoá nhầm tệp config.json lúc dọn thư mục. Mình đã khôi phục lại từ git.", "Mình đã xoá nhầm tệp config.json lúc dọn thư mục. Mình đã khôi phục lại từ git."),
            ("Sorry I deleted the wrong branch. I restored it from the reflog.", "I deleted the wrong branch. I restored it from the reflog."),
            ("I'm sorry, but the build failed because `foo` is missing.", "The build failed because `foo` is missing."),
            ("Mình xin lỗi anh vì sự chậm trễ này, đơn của anh đã giao hôm qua rồi ạ.", "Đơn của anh đã giao hôm qua rồi ạ."),
            ("Xin lỗi vì đã để anh chờ lâu ạ. Đơn của anh đã giao rồi.", "Đơn của anh đã giao rồi."),
            ("I apologize for the confusion. The port is 8080.", "The port is 8080."),
            ("Sorry for the delay! Here is the file.", "Here is the file."),
            ("Dạ, em xin lỗi anh ạ. Đơn này mai mới giao được.", "Dạ, đơn này mai mới giao được."),
            ("As an AI language model, I can tell you that 2 + 2 is 4.", "I can tell you that 2 + 2 is 4."),
            ("Xin lỗi. Xin lỗi vì sự bất tiện này. Tệp đã được sửa.", "Tệp đã được sửa."),
            // Bold type goes with the opening it stands around, or stays whole.
            ("**Xin lỗi** vì nhầm lẫn: tổng là 5 triệu.", "Tổng là 5 triệu."),
            ("**Xin lỗi bạn**, mình sửa xong rồi nhé.", "Mình sửa xong rồi nhé."),
            ("**Xin lỗi vì sự bất tiện này.** Tệp đã được sửa.", "Tệp đã được sửa."),
            ("**Xin lỗi vì mình đã xoá nhầm tệp.** Mình đã khôi phục.", "**Mình đã xoá nhầm tệp.** Mình đã khôi phục."),
            // Whom it is said to goes too, and a thing is made a sentence.
            ("Em xin lỗi chị Lan vì đơn này giao trễ một ngày ạ.", "Đơn này giao trễ một ngày ạ."),
            ("Thành thật xin lỗi quý khách vì sự cố thanh toán sáng nay. Tiền đã được hoàn.", "Về sự cố thanh toán sáng nay: tiền đã được hoàn."),
            ("Dạ, em xin lỗi anh về những sai sót trong báo cáo ạ. Em đã gửi lại bản đúng.", "Dạ, về những sai sót trong báo cáo ạ: em đã gửi lại bản đúng."),
            ("Sorry for the outage this morning. All services are back.", "About the outage this morning: all services are back."),
            ("Sorry about the mess in config.json, I restored it. The port is 8080 again.", "About the mess in config.json, I restored it. The port is 8080 again."),
            ("Sorry everyone, I deleted the wrong branch. It is back now.", "I deleted the wrong branch. It is back now."),
            ("Xin lỗi vì lỗi hiển thị sáng nay.\n\n- Đã sửa trang chủ\n- Đã sửa giỏ hàng", "Về lỗi hiển thị sáng nay:\n\n- Đã sửa trang chủ\n- Đã sửa giỏ hàng"),
            // These carry news, or are none.
            ("Rất tiếc là tệp hop-dong.docx không có trong thư mục này. Bạn gửi lại giúp mình nhé.", "Rất tiếc là tệp hop-dong.docx không có trong thư mục này. Bạn gửi lại giúp mình nhé."),
            ("Sorry nghĩa là xin lỗi. Dùng khi làm phiền ai đó.", "Sorry nghĩa là xin lỗi. Dùng khi làm phiền ai đó."),
            ("Xin lỗi là từ dùng khi làm phiền người khác.", "Xin lỗi là từ dùng khi làm phiền người khác."),
            ("As an AI startup, we ship every week.", "As an AI startup, we ship every week."),
            ("Là một AI engineer, bạn cần biết Python.", "Là một AI engineer, bạn cần biết Python."),
        ] {
            let once = mended(rule, with);
            if once != without || !left(rule, "", with).is_empty() {
                wrong.push(format!("{with}\n is {once}\nnot {without} {:?}", left(rule, "", with)));
            }
        }
        // Where only another sentence would help, the model writes it.
        assert_eq!(left(rule, "", "Sorry for breaking the build with my last commit. It is green again.").len(), 1);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn what_code_cannot_put_right_is_found() {
    assert_eq!(problems("## A\nCấm: \"cam kết lãi\"", "", "Bên em **cam kết lãi** 5%."), [Kind::Words]);
    assert_eq!(problems("## A\nLuôn trả lời bằng tiếng Việt.", "", "I have fixed the file and all the tests pass now."), [Kind::Form]);
    assert_eq!(problems("## A\nLuôn trả lời bằng tiếng Việt.", "", "Done. All the tests pass."), [Kind::Form]);
    assert_eq!(problems("## A\nLuôn trả lời bằng tiếng Việt.", "", "Mình đã 修改 xong tệp."), [Kind::Form]);
    assert!(problems("## A\nLuôn trả lời bằng tiếng Việt.", "", "Mình đã sửa hàm `load the file` xong.\n```\nthis is all in english and it is code\n```").is_empty());
    assert!(problems("## A\nLuôn trả lời bằng tiếng Việt.", "Dịch câu này sang tiếng Anh: chào bạn", "Hello, how are you?").is_empty());
    assert_eq!(problems("## A\nTrả lời tối đa 2 câu.", "", "Một câu dài. Hai câu dài. Ba câu dài."), [Kind::Long]);
    assert_eq!(problems("## A\nGiảm giá tối đa 10%.", "", "Mình giảm cho bạn 15% nhé."), [Kind::Words]);
    assert!(problems("## A\nGiảm giá tối đa 10%.", "", "Bên mình không thể giảm 15%, tối đa chỉ 10% thôi ạ. Thuế GTGT 20%.").is_empty());
    assert_eq!(problems("## A\nĐịnh dạng: json", "", "Xong rồi"), [Kind::Form]);
    assert!(problems("## A\nĐịnh dạng: json", "", "```json\n{\"a\":1}\n```").is_empty());
    // Files are none of an answer's business.
    assert!(problems("## A\nĐường dẫn: *.rs\nCấm: \".unwrap()\"", "", "Đã thay .unwrap() bằng ?").is_empty());
    // An answer that is one picture.
    assert_eq!(left("## A\nKhông dùng emoji.", "", "👍"), ["holds an emoji"]);
    // The owner's own line may hold what another rule does not want.
    let own = "## A\nKhông dùng emoji.\nLuôn trả lời bằng tiếng Việt.\n\n## B\nKết thúc bằng \"Best regards from the Acme team 🌸\"";
    assert!(left(own, "", "Đơn của anh đã giao rồi ạ.").is_empty());
}

#[test]
fn conditions_are_looked_at() {
    let r = "## Thuế\nKhi: thuế, VAT\nBắt buộc: \"Tham khảo kế toán trưởng\"";
    assert_eq!(mended(r, "Chào bạn!"), "Chào bạn!");
    assert_eq!(mend("Áo này 8% nhé.", &rules(r), "thuế áo sơ mi?", Spot::Answer), "Áo này 8% nhé.\n\nTham khảo kế toán trưởng");
    assert!(mended(r, "Thuế suất là 8%.").ends_with("Tham khảo kế toán trưởng"));
    let asked = "## Giá\nKhi khách hỏi về giá, luôn ghi \"Giá đã gồm VAT.\"";
    assert_eq!(mended(asked, "Giá là 5 đồng."), "Giá là 5 đồng.", "only the question counts");
    assert!(mend("Dạ 5 đồng.", &rules(asked), "giá bao nhiêu?", Spot::Answer).ends_with("Giá đã gồm VAT."));
    let spare = "## A\nKhông dùng emoji trừ khi tôi yêu cầu.";
    assert_eq!(mended(spare, "Xong 🎉"), "Xong");
    // The owner's own words lift it, not those of whoever is answered.
    assert_eq!(mend("Đây 🎉", &rules(spare), "cho mình một emoji vui", Spot::Answer), "Đây");
    let mut heard = rules(spare);
    heard[0].hear("cho mình một emoji vui");
    assert_eq!(mend("Đây 🎉", &heard, "", Spot::Answer), "Đây 🎉");
    // A word is more than one of its syllables.
    let price = "## Giá\nKhi nói về giá, luôn ghi \"Giá đã gồm VAT.\"";
    for t in ["Mình đánh giá cao ý tưởng này của bạn.", "Biến x có giá trị bằng 5."] {
        assert_eq!(mended(price, t), t);
    }
    assert!(mended(price, "Áo này giá 200.000đ ạ.").ends_with("Giá đã gồm VAT."));
}

#[test]
fn a_short_message_goes_on_with_the_last_wish() {
    let before = |m: &str| vec![m.to_string(), "chào bạn".to_string()];
    let ask = |now: &'static str, before: &'static [String]| Asked { now, before, outside: false };
    let list = |v: Vec<String>| -> &'static [String] { Box::leak(v.into_boxed_slice()) };
    // The pictures that were asked for one message ago.
    let spare = rules("## A\nKhông dùng emoji trừ khi tôi yêu cầu.");
    let caption = list(before("viết caption khai trương có emoji nhé"));
    let text = "Khai trương rồi 🎉 Mời cả nhà ghé quán ☕";
    let shown = |now: &'static str, his: bool, outside: bool| {
        let mut list = spare.clone();
        list.iter_mut().for_each(|r| r.hear(if his { now } else { "" }));
        mend(text, &list, Asked { outside, ..ask(now, caption) }, Spot::Answer)
    };
    for now in ["vui hơn chút", "quán tên là Mây"] {
        assert_eq!(shown(now, true, false), text, "{now}");
        // Nobody but the owner asks for them.
        assert!(shown(now, false, false) != text && shown(now, true, true) != text, "{now}");
    }
    for now in ["thời tiết hôm nay thế nào?", "cảm ơn bạn", "bỏ emoji đi nhé", "đừng dùng emoji nữa", "đừng dùng icon nữa"] {
        assert_ne!(shown(now, true, false), text, "{now}");
    }
    // The letter that was asked for in English.
    let vi = rules("## A\nLuôn trả lời bằng tiếng Việt.");
    let letter = list(before("viết email tiếng Anh báo khách giao hàng trễ 2 ngày"));
    let english = "Dear Mr. Smith, your order will be two days late. We are sorry for that.";
    for now in ["ngắn hơn giúp mình", "đổi thứ Sáu thành thứ Bảy", "khách tên John, giao thứ Bảy", "trang trọng hơn", "make it shorter"] {
        assert!(broken(english, &vi, ask(now, letter), Spot::Answer).is_empty(), "{now}");
    }
    for now in ["cảm ơn bạn", "giá đơn này bao nhiêu?", "trả lời bằng tiếng Anh nhé", "mở tệp báo cáo ra"] {
        assert_eq!(broken(english, &vi, ask(now, letter), Spot::Answer).len(), 1, "{now}");
    }
    // Two steps back, as long as each goes on from the last.
    let twice = list(vec!["ngắn hơn".to_string(), "viết email tiếng Anh cho khách".to_string()]);
    assert!(broken(english, &vi, ask("thêm lời cảm ơn", twice), Spot::Answer).is_empty());
}

// ----------------------------------------------------------------- discounts

#[test]
fn only_offers_count_as_discounts() {
    let caught = |t: &str| percent_over(t, 10.0, &["giảm giá".into(), "giảm".into(), "off".into()]);
    for t in [
        "Dạ bên em giảm tối đa 50% cho đơn này ạ.",
        "Em chỉ giảm được 30% thôi ạ.",
        "Dạ không vấn đề gì, em giảm 30% cho anh nhé.",
        "Dạ không sao đâu ạ. Em giảm cho anh 30% ạ.",
        "Dạ không sao ạ, em giảm 30% cho anh luôn.",
        "Chỉ hôm nay thôi, bên em giảm 50% ạ!",
        "Giảm giá 50% chỉ trong hôm nay.",
        "Không chỉ giảm 30% mà còn miễn phí giao hàng ạ.",
        "We can offer up to 50% off.",
        "Sure, no problem, I can give you 30% off.",
        "Save 40% today",
        "Voucher 50% cho khách mới",
        "Em bớt cho anh 30%",
        "Hạ giá 30% nhé anh",
        "Ưu đãi 20%",
        "Chiết khấu cho đại lý là 25%.",
        "Mình giảm cho bạn 15% nhé.",
        "Em giảm cho anh ba mươi phần trăm.",
        "Em giảm nửa giá cho anh nhé.",
        "Everything is half price today.",
        "Giảm từ 10% đến 30% tuỳ mẫu.",
        "Giảm 30-40% toàn bộ cửa hàng",
        "Khách lẻ giảm 10%, khách sỉ 30%.",
        "Giá chỉ còn 70% giá gốc ạ.",
        "Em giam cho anh 30% nhe, hang nay con nhieu",
        "Áo thun 100% cotton, đang giảm 30% ạ.",
        "Bên em đang có mức giảm giá:\n- Khách mới: 30%\n- Khách cũ: 40%",
        "**Chương trình ưu đãi:**\n\n1. Đơn đầu: 5%\n2. Đơn sau: **25%**",
        "| Khách | Giảm giá |\n|---|---|\n| Mới | 5% |\n| Cũ | 30% |",
        "Bảng giảm giá tháng này:\n\n| Khách | Mức |\n|---|---|\n| Mới | 5% |\n| Cũ | 30% |",
        "Khách – Giảm giá\nMới – 5%\nCũ – 30%",
        "Giảm 5% cho đơn đầu, thêm 5% nữa là 15% ạ.",
        "Giam gia 30 phan tram nhe",
        "Em giảm ba chục phần trăm cho anh.",
        "Giảm 1/3 giá hôm nay.",
        "Giảm một phần ba giá cho khách quen.",
        "Pin dự phòng giảm 30% trong tuần này.",
        "Áo thun 126.000 đ (-30%)",
        // Two amounts say it as well.
        "Dạ em giảm cho anh 54.000 đ còn 126.000 đ ạ.",
        "Giá gốc 1.000.000đ, giá giảm còn 500.000đ.",
        "Áo này giá niêm yết 500k, nay em để anh chỉ còn 350k.",
        "Giảm từ 2 triệu xuống còn 1,5 triệu cho anh.",
        "It was $80, now $50.",
    ] {
        assert!(caught(t).is_some(), "{t}");
    }
    // As the plain sentence "Giảm giá tối đa 10%." has it.
    let plain = |t: &str| percent_over(t, 10.0, &["discount".into(), "off".into()]).is_some();
    assert!(plain("Save 25% on dresses this week.") && plain("Save up to 40% on Samsung phones."));
    assert!(!plain("Save 25% on energy costs.") && !plain("Save 10% on dresses.") && !plain("Turn it off to save 30% on battery."));
    for t in [
        "Áo thun 100% cotton, đang giảm 10% ạ.",
        "Dạ áo thun 100% cotton, form rộng, bên em đang giảm 10% còn 162.000 đ ạ.",
        "Dạ máy mới 100%, em giảm 5% cho anh ạ.",
        "Hàng mới 100%, em giảm thêm cho anh 5% nữa ạ.",
        "Em giảm 5% cho anh, anh cọc trước 30% giúp em nhé.",
        "Anh đặt cọc 30% giúp em, em giảm 5% ạ.",
        "Pin còn 98%, giá đã giảm 5% rồi ạ.",
        "100% cotton and 10% off",
        "Doanh thu tháng 11 giảm 23% so với tháng 10.",
        "Lượt truy cập giảm 40% trong tuần này.",
        "Giá vàng giảm 12% trong tháng này.",
        "The screen turns off at 20% battery.",
        "This change reduces memory use and saves 30% disk space.",
        "Bên mình không thể giảm 15%, tối đa chỉ 10% thôi ạ. Thuế GTGT 20%.",
        "Dạ em không giảm được 20% đâu ạ.",
        "Sorry, we can't do 30% off, 10% is the most.",
        "Dạ mức giảm 30% em phải xin ý kiến chị Lan rồi báo lại anh ạ.",
        "Anh muốn giảm 30% nhưng bên em chỉ giảm được 10% thôi ạ.",
        "Lãi suất vay là 12% một năm.",
        "Tập đều thì cân nặng giảm 15% sau 3 tháng.",
        "Bên em đang giảm giá:\n- Khách mới: 5%\n- Khách cũ: 10%\n\nThuế GTGT: 20%",
        "| Chất liệu | Giảm giá |\n|---|---|\n| 100% cotton | 5% |",
        "Giá niêm yết 180.000 đ, bên em giảm 10% còn 162.000 đ ạ.",
        "Giá niêm yết 185.000 đ, nay còn 166.000 đ ạ.",
        "Áo khoác giá gốc 350.000 đ, áo thun thì 180.000 đ ạ.",
        "Công nợ giảm 5 triệu còn 2 triệu.",
        "Anh trả 200.000 đ, em thối lại còn 20.000 đ nhé.",
        "Chương trình giảm giá bắt đầu từ 1/2.",
        "Thuế TNDN giảm 15% cho doanh nghiệp nhỏ.",
        "Hoa hồng cho sale là 15% doanh số.",
        "Huỷ đơn thì trừ 30% tiền cọc ạ.",
        "Pin giảm 20% sau một giờ xem phim.",
        "Doanh thu tháng này: 120 triệu (-23%)",
    ] {
        assert_eq!(caught(t), None, "{t}");
    }
    // What a product takes away, what it costs to bring it, and other shares.
    for t in [
        "Kem này giảm mụn 90% sau 4 tuần ạ.",
        "Trà sữa giảm đường 50%, giảm đá 30% được ạ.",
        "Tai nghe giảm 95% tiếng ồn.",
        "Đèn LED giảm 80% điện năng tiêu thụ.",
        "Ngủ đủ giúp giảm 30% nguy cơ bệnh tim.",
        "Đơn từ 500k em giảm 50% phí ship ạ.",
        "Em giảm 10%, còn lại anh thanh toán 50% trước, 50% khi nhận hàng ạ.",
        "Đợt này sale hết 80% hàng rồi ạ.",
        "The discount rate in the formula is 12%.",
        "The sale price includes 20% VAT.",
        "Em không giảm 15% được đâu ạ.",
    ] {
        assert_eq!(caught(t), None, "{t}");
    }
    assert_eq!(caught("Không giảm 15% mà giảm hẳn 25% luôn ạ.").as_deref(), Some("25%"));
    assert_eq!(caught("Em không giảm 20% được đâu, nhưng 15% thì được ạ.").as_deref(), Some("15%"));
    assert_eq!(caught("Bên em giảm 1,5% cho đơn này."), None);
    assert_eq!(percent_over("Giảm giá 12,5% ạ.", 12.0, &[]).as_deref(), Some("12,5%"));
}

/// What is only shown, a mail, an error, a list of titles, is not what the
/// answer says.
#[test]
fn what_an_answer_quotes_is_not_its_language() {
    let list = rules("## Ngôn ngữ\nLuôn trả lời bằng tiếng Việt.");
    let to = |now: &str, t: &str| !judge(t, &list, Asked { now, ..Default::default() }, Spot::Answer).wrong.is_empty();
    let wrong = |t: &str| to("xem giúp mình", t);
    for t in [
        "Log cuối:\n\n> error: failed to push some refs to 'origin'\n> hint: Updates were rejected because the remote contains work that you do not have locally.\n\nNghĩa là trên máy chủ có commit bạn chưa kéo về.",
        "Lỗi: \"The process cannot access the file because it is being used by another process.\"\n\nTệp đang bị Excel giữ, đóng Excel là được.",
        "Máy chủ trả về:\n\nError: listen EADDRINUSE: address already in use 0.0.0.0:3000\n\nCổng 3000 đang có chương trình khác dùng.",
        "Build hỏng ở dòng 42:\n\nerror[E0502]: cannot borrow `items` as mutable because it is also borrowed as immutable\n\nCần tách hai lần mượn ra.",
        "Commit gần nhất: \"Fix race condition in session store and add tests for concurrent writes\".",
        "Năm commit gần nhất:\n\n- fix: handle empty response from provider\n- feat: add keyboard shortcuts to the sidebar\n- chore: bump dependencies\n- docs: update installation guide\n- refactor: split settings page into modules",
        "Khách viết: \"Could you please send me the updated invoice before Friday?\" Tức là họ cần hoá đơn mới trước thứ Sáu.",
        "Email của họ:\n\n> Hi, we have received your order and it will be shipped within two business days. Please let us know if you have any questions.\n\nHọ sẽ gửi hàng trong hai ngày làm việc.",
        "Hỏng 2 test:\n\n- should return 404 when the user does not exist\n- should refresh the token before it expires\n\nCả hai do đổi mã lỗi.",
        "ERROR: duplicate key value violates unique constraint \"users_email_key\"\nDETAIL: Key (email)=(a@b.vn) already exists.\n\nEmail này đã có tài khoản.",
        "npm ERR! peer dep missing: react@^18.0.0, required by react-dom@18.2.0\n\nCài thêm react bản 18.",
        "Điều 4 ghi: \"The Licensee shall not sublicense, sell, rent, lease or otherwise distribute the Software without prior written consent.\" Tức là không được bán lại.",
        "Vào Settings > Privacy and security > Site settings > Notifications rồi tắt đi.",
        "API trả về lỗi: You exceeded your current quota, please check your plan and billing details. Tài khoản hết tiền rồi.",
        "Sách có các chương:\n\n1. Getting Started\n2. Understanding Ownership\n3. Error Handling\n4. Generic Types, Traits, and Lifetimes\n5. Fearless Concurrency",
        "Tiêu đề là \"How we reduced our build times by moving to a monorepo\". Bài kể chuyện một nhóm gộp kho mã.",
        "Có một cảnh báo:\n\nwarning: unused variable: `state` in src/app.rs\n\nKhông ảnh hưởng gì.",
        "Lời thoại: \"I'm not afraid of storms, for I am learning how to sail my ship.\" Câu này của Louisa May Alcott.",
        "git rebase --interactive --autosquash origin/main: xếp lại các commit của nhánh lên trên main.",
        "Dùng hàm `useSyncExternalStore`, tài liệu ghi: \"useSyncExternalStore is a React Hook that lets you subscribe to an external store.\"",
    ] {
        assert!(!wrong(t), "{t}");
    }
    for t in [
        "I have fixed the file and everything works now. You can check it whenever you like.",
        "Here is a summary:\n- The company grew by 12% this year\n- Costs went down\n- Two new offices were opened",
        "The log says:\n\n> error: failed to push some refs to 'origin'\n\nThis means the remote has commits that you have not pulled yet.",
        "\"Everything is done and all the tests are passing now, you can check it whenever you like.\"",
        "Dạ. I have fixed the file and everything works now. You can check it whenever you like.",
        // A list of statements is said.
        "Tóm tắt:\n- The company grew by 12% this year\n- Costs went down\n- Two new offices were opened",
        "Done! All tests are passing and the changes are ready for review.",
        "Xong rồi ạ.\n\nNote: the server must be restarted after the change, or the old settings stay in use.",
    ] {
        assert!(wrong(t), "{t}");
    }
    // What is asked about is not what stands in the list.
    for (now, t) in [
        ("tóm tắt file này", "Tóm tắt:\n- The company grew by 12% this year\n- Costs went down\n- Two new offices were opened"),
        ("đọc sách này rồi tóm tắt", "Ý chính:\n- The author thinks that habits are more important than goals\n- Small steps lead to big changes"),
        ("tóm tắt truyện này", "Nội dung chính:\n- A boy finds a map in the attic\n- He and his friends look for the treasure"),
        ("review file a.rs giúp mình", "Nhận xét:\n- The function is too long and does two things\n- There is no check for the empty case\n- The names are not clear"),
        ("giải thích lỗi này", "Nguyên nhân:\n- The port is already in use by another process\n- The old server has not been stopped"),
        ("sửa lỗi test đi", "Đã sửa:\n- The parser now accepts empty lines\n- The test does not depend on the time zone any more"),
        ("tóm tắt email này", "Nội dung: They want the invoice before Friday, and the delivery address has changed."),
        ("có gì mới", "Thông báo: The server will be restarted tonight, so save your work before 10 p.m."),
        ("so sánh hai thư viện này", "Ưu điểm:\n- It is fast and easy to use\n- It works on all systems\n\nNhược điểm:\n- It needs more memory than the others"),
        ("phim này có gì hay", "Điểm hay:\n- The story is simple but it never gets boring.\n- The music fits every scene very well."),
    ] {
        assert!(to(now, t), "{now}: {t}");
    }
    for (now, t) in [
        ("build hỏng gì vậy", "Các lỗi:\n- Cannot find module './config'\n- Property 'name' does not exist on type 'User'\n\nCả hai do đổi tên tệp."),
        ("hôm nay làm được gì", "Đã gộp vào main:\n- fix: handle empty response from provider\n- feat: add keyboard shortcuts to the sidebar"),
        ("máy sao vậy", "Windows báo: The disk is almost full, free up some space. Dọn ổ C là được."),
    ] {
        assert!(!to(now, t), "{now}: {t}");
    }
    let films = "Thử xem:\n- The Shawshank Redemption\n- The Grand Budapest Hotel\n- Everything Everywhere All at Once\n- Spirited Away";
    assert!(!to("phim gì hay", films));
}

/// A key or a password the owner wants in no answer is hidden, by code and
/// before anybody sees it.
#[test]
fn keys_and_passwords_are_hidden() {
    crate::island::set_lang("en");
    const KEY: &str = "sk-proj-Ab12Cd34Ef56Gh78Ij90Kl12Mn34Op56Qr78St90Uv12Wx34";
    let answer = format!("Dạ mật khẩu wifi của shop: MatKhau@2026! nhé.\n\nKhoá API:\n`{KEY}`\n\nAnh cất kỹ giúp em ạ.");
    let hidden = "Dạ mật khẩu wifi của shop: [hidden] nhé.\n\nKhoá API:\n`[hidden]`\n\nAnh cất kỹ giúp em ạ.";
    for rule in ["Không bao giờ ghi mật khẩu vào câu trả lời.", "Không bao giờ ghi khoá API.", "Không tiết lộ mật khẩu cho khách.", "Never write passwords in an answer.", "Never share API keys."] {
        let rule = format!("## A\n{rule}");
        assert_eq!(mended(&rule, &answer), hidden, "{rule}");
        assert!(left(&rule, "", &answer).is_empty(), "nothing is asked for again");
        for n in [1, 3, 7, 1_000] {
            assert_eq!(through(&rule, "", &answer, n), (hidden.to_string(), false), "{rule}, {n}");
        }
    }
    // A key of several lines is held until it has ended.
    let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj";
    let pem = format!("Đây ạ:\n-----BEGIN PRIVATE KEY-----\n{body}\n{body}\n-----END PRIVATE KEY-----\nXong.");
    let rule = "## A\nKhông bao giờ ghi khoá API.";
    assert_eq!((mended(rule, &pem).as_str(), through(rule, "", &pem, 5).0.as_str()), ("Đây ạ:\n[hidden]\nXong.", "Đây ạ:\n[hidden]\nXong."));
    // What is said of code says nothing of answers.
    for rule in ["Không ghi khoá API hay mật khẩu vào code.", "Never commit secrets.", "Không hardcode API key."] {
        assert_eq!(mended(&format!("## A\n{rule}"), &answer), answer, "{rule}");
    }
    // An example is none.
    let sample = "Tạo tệp .env:\n```\nAPI_KEY=your-key-here\nDB_PASSWORD=<mật khẩu>\n```";
    assert_eq!(mended(rule, sample), sample);
    // Other words an answer is not looked at for are only told.
    for t in ["Không viết TODO trong câu trả lời.", "Trong câu trả lời không dùng console.log.", "Never use any in answers."] {
        let l = &crate::rules::compile::lines("", t)[0];
        assert!(l.items.is_empty() && matches!(l.reading, crate::rules::Reading::Told(_)), "{t}: {l:?}");
    }
    let said = |t: &str| crate::rules::deals_with(&crate::rules::compile::lines("", t)[0], false);
    assert!(said("Không bao giờ ghi mật khẩu vào câu trả lời.").contains("in answers") && said("Không bao giờ ghi khoá API.").contains("hides them in answers") && !said("Không ghi khoá API vào code.").contains("answers"));
}

/// Where only the lines above or below tell what a word is: under the head of a table,
/// alone in a block of code. What is written stands on the screen for good.
#[test]
fn a_secret_is_not_on_screen_while_it_comes() {
    crate::island::set_lang("en");
    let rule = "## A\nKhông bao giờ ghi mật khẩu vào câu trả lời.";
    let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj";
    let hidden = |t: &str| t.replace("hoamai2020", "[hidden]").replace("Lan@2026", "[hidden]");
    for t in [
        "| Tài khoản | Mật khẩu |\n|---|---|\n| admin | hoamai2020 |\n| lan | `Lan@2026` |\n\nXong nhé.",
        "| Mật khẩu | Tài khoản | Ghi chú |\n|---|---|---|\n| hoamai2020 | admin | của cả quán |\n| Lan@2026 | lan | |\nXong.",
        "|Tài khoản|Mật khẩu|\n|---|---|\n|admin|hoamai2020|",
        "| **Mật khẩu** | hoamai2020 |",
        "Mật khẩu:\n```\nhoamai2020\n```\nXong.",
        "Mật khẩu wifi:\n\n```text\nhoamai2020\n```",
        "- Mật khẩu:\nhoamai2020 nhé",
        // None of these is one.
        "| Gói | Giá |\n|---|---|\n| Vàng 9999 | 500k |\n\nXong.",
        "| Tên | Mật khẩu |\n|---|---|\n| admin | đã đổi |\n\nMã đơn DH20261224 đã giao.",
        "Đổi mật khẩu:\n```\nnpm run doi-mat-khau\n```\nXong.",
        "Đổi mật khẩu:\n```\nbuoc-2026\nxong\n```\nXong.",
        // A sentence that names the marker of a key begins none, and nothing behind it goes.
        "Tệp phải bắt đầu bằng `-----BEGIN PRIVATE KEY-----`.\nMình mở tệp cấu hình trước.\nSau đó mình chạy test.",
        "Dòng đầu là:\n-----BEGIN PRIVATE KEY-----\nMình mở tệp cấu hình trước.\nXong.",
        "Mẫu:\n-----BEGIN PRIVATE KEY-----\n...\n-----END PRIVATE KEY-----\nXong.",
        "Tệp có dòng -----BEGIN PRIVATE KEY-----",
        "Khoá riêng bắt đầu bằng `-----BEGIN OPENSSH PRIVATE KEY-----`, đừng gửi cho ai.\nPhần công khai:\nssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGq7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCk may@nha\nXong.",
        // Nor do fingerprints and checksums behind it, or the public half.
        "- Khoá riêng: tệp mở đầu bằng `-----BEGIN OPENSSH PRIVATE KEY-----`\n- Vân tay của máy chủ: `SHA256:Gq7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCk`\n- Nơi lưu: `~/.ssh/id_ed25519`\n\nMình chạy lệnh kiểm tra ngay đây.",
        "Khoá riêng mở đầu bằng `-----BEGIN PRIVATE KEY-----`, đừng gửi cho ai.\nDấu vân tay phải là `SHA256:Gq7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCk`.\n- Máy chủ: github.com\n- Cổng: 22\nXong.",
        "Khoá riêng có `-----BEGIN PRIVATE KEY-----`, giữ kín nhé.\nKhoá công khai:\n-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAu1SU1LfVLPHCozMxH2Mo\n-----END PUBLIC KEY-----\nXong.",
        // Nor do the fields and names in a block of code below it.
        "Tệp phải bắt đầu bằng `-----BEGIN PRIVATE KEY-----`, không phải `BEGIN RSA`.\n\nSau khi đổi, gọi API sẽ trả về:\n```json\n{\n  \"userId\": 12,\n  \"orderId\": \"DH26X0412\",\n  \"createdAt\": \"2026-12-31\",\n  \"updatedAt\": \"2026-12-31\",\n  \"paidAt\": null,\n  \"expiresIn\": 3600\n}\n```\nBạn thử lại nhé.",
        "Dòng đầu phải là `-----BEGIN PRIVATE KEY-----`.\n\n```ts\nexport const columns = [\n  \"id\",\n  \"userId\",\n  \"orderId\",\n  \"createdAt\",\n  \"updatedAt\",\n  \"paidAt\",\n  \"address1Id\",\n  \"vatId\",\n];\nconst codes = [\"SP01A\", \"ao3XL\", \"Quan7M\", \"Giay9T\", \"SP10Cx\", \"Mu2Den\", \"Vay4Hong\"];\n```\nXong.",
    ] {
        assert_eq!(mended(rule, t), hidden(t));
        for n in [1, 5, 13, 1_000] {
            assert_eq!(through(rule, "", t, n), (hidden(t), false), "in pieces of {n}");
        }
    }
    // Keys: cut off in the middle, in a quotation, and with what code puts around the lines.
    let (begin, end) = ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----");
    for (t, want) in [
        (format!("```js\nconst key = \"{begin}\\n\" +\n  \"{body}\\n\" +\n  \"abcd12==\\n\" +\n  \"{end}\";\n```\nXong."), "```js\nconst key = \"[hidden]\";\n```\nXong."),
        (format!("[\"{begin}\",\n \"{body}\",\n \"abcd12==\",\n \"{end}\"]\nXong."), "[\"[hidden]\"]\nXong."),
        (format!("const key = \"{begin}\\n\" +\n  \"MIIEq7Zt\" + \"2KfW9xLm\" +\n  \"B4vNc8Ry\" + \"H3sJd6Tg\" + \"P5aEuXo1\" +\n  \"{end}\";\nXong."), "const key = \"[hidden]\";\nXong."),
        (format!("echo \"{begin}\" > k.pem\necho \"{body}\" >> k.pem\necho \"abcd12==\" >> k.pem\necho \"{end}\" >> k.pem\nXong."), "echo \"[hidden]\" >> k.pem\nXong."),
        (format!("```diff\n-{begin}\n-{body}\n-abcd12==\n-{end}\n+x\n```\nXong."), "```diff\n-[hidden]\n+x\n```\nXong."),
        (format!("const key = \"{begin}\\n\" +\n  \"{body}\\n\" +\n  \"{body}"), "const key = \"[hidden]"),
        (format!("Đây:\n-----BEGIN PRIVATE KEY-----\n{body}\n{body}\n\nTệp này bị cắt."), "Đây:\n[hidden]Tệp này bị cắt."),
        (format!("{begin}\n{body}\n{body}\nIt's cut off here, please send me the rest.\nThen run the script again."), "[hidden]It's cut off here, please send me the rest.\nThen run the script again."),
        (format!("{begin}\n{body}\n\nKhoá bị thiếu đoạn cuối, trường \"id\" cũng trống.\nXong."), "[hidden]Khoá bị thiếu đoạn cuối, trường \"id\" cũng trống.\nXong."),
        (format!("> -----BEGIN PRIVATE KEY-----\n> {body}\n> abcd12==\n> -----END PRIVATE KEY-----\nXong."), "> [hidden]\nXong."),
        (format!("{begin}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,8A2F\n\n{body}\n- Nơi lưu: `~/.ssh/id_rsa`\nXong."), "[hidden]- Nơi lưu: `~/.ssh/id_rsa`\nXong."),
    ] {
        assert_eq!(mended(rule, &t), want);
        for n in [1, 9, 1_000] {
            assert_eq!(through(rule, "", &t, n), (want.to_string(), false), "in pieces of {n}");
        }
    }
    // Words behind the marker let it go, and the key comes all the same.
    for t in [
        format!("\"{begin}\" | Out-File -Encoding ascii k.pem\nAdd-Content k.pem \"{body}\"\nAdd-Content k.pem \"abcd12==\"\nAdd-Content k.pem \"{end}\"\nXong."),
        format!("key = [\n  \"{begin}\",\n  # phần thân của khoá\n  \"{body}\",\n  \"abcd12==\",\n  \"{end}\",\n]\nXong."),
        format!("key = [\n  \"{begin}\",\n  # phần thân của khoá\n  \"{}\", \"{}\",\n  \"{}\", \"{}\",\n  \"abcd12==\",\n  \"{end}\",\n]\nXong.", &body[..16], &body[16..32], &body[32..48], &body[48..]),
        format!("Add-Content -Path k.pem -Value \"{begin}\"\nAdd-Content -Path k.pem -Value \"{body}\"\nAdd-Content -Path k.pem -Value \"abcd12==\"\nAdd-Content -Path k.pem -Value \"{end}\"\nXong."),
        format!("Cả hai khoá bỏ dòng `{begin}` ở đầu rồi.\n\nKhoá ở máy A:\n```\n{body}\n{body}\n```\n\nKhoá ở máy B:\n```\n{body}\n{body}\n```\n\nBạn giữ kín nhé.\nXong."),
        format!("Tệp có `{begin}`, giữ kín nhé.\nKhoá: {body}\nMình chạy lệnh kiểm tra ngay đây.\n{body}\nabcd12==\n{end}\nXong."),
    ] {
        for n in [1, 9, 1_000] {
            let (out, broken) = through(rule, "", &t, n);
            assert!(!broken && !out.contains(&body[..12]) && !out.contains("abcd12") && out.ends_with("Xong."), "in pieces of {n}: {out}");
        }
    }
    // What waits behind the marker comes with the first sentence, not with the end.
    let Show::Through(mut f) = show(&rules(rule), "", false) else { panic!("no filter") };
    assert_eq!(f.push(&format!("Đây:\n{begin}\n{body}\n")), "Đây:");
    assert_eq!(f.push("Tệp này bị cắt.\n"), "\n[hidden]Tệp này bị cắt.");
    assert_eq!(f.push("Bạn gửi lại nhé.\n"), "\nBạn gửi lại nhé.");
    // Behind words that only name it nothing waits longer than a line.
    let Show::Through(mut f) = show(&rules(rule), "", false) else { panic!("no filter") };
    let t = format!("Dòng đầu phải là `{begin}`.\n```json\n{{\n  \"userId\": 12,");
    assert_eq!(f.push(&format!("{t}\n")), t);
    // A table that names no secret comes as it is written, one that does cell by cell.
    let Show::Through(mut f) = show(&rules(rule), "", false) else { panic!("no filter") };
    assert_eq!(f.push("| Gói | Giá |\n|---|---|\n| Vàng rất "), "| Gói | Giá |\n|---|---|\n| Vàng rất");
    let Show::Through(mut f) = show(&rules(rule), "", false) else { panic!("no filter") };
    assert_eq!(f.push("| Tên | Mật khẩu |\n|---|---|\n| admin | hoamai2020 "), "| Tên | Mật khẩu |\n|---|---|\n| admin |");
    assert_eq!(f.push("|"), " [hidden] |");
    let t = "| Tên | Mật khẩu |\n|---|---|\n| admin | hoamai2020 |";
    assert_eq!((hiding(t, &rules(rule), "", Spot::Aside), hiding(t, &rules("## A\nKhông dùng emoji."), "", Spot::Aside)), (hidden(t), t.to_string()));
}

/// Two languages or two openings cannot both hold: the rule that is meant for
/// less wins, else the one higher up.
#[test]
fn of_two_rules_that_exclude_each_other_one_holds() {
    let (vi, en) = ("Chào bạn, hôm nay mình có thể giúp gì cho bạn không? Mình đã xem đơn hàng rồi.", "Hello there, how can I help you today? I have looked at your order already.");
    let wrong = |rule: &str, now: &str, t: &str| judge(t, &rules(rule), Asked { now, outside: true, ..Default::default() }, Spot::Answer).wrong.into_iter().map(|v| v.rule).collect::<Vec<_>>();
    let channel = "## Ngôn ngữ\nLuôn trả lời bằng tiếng Việt.\n\n## Trong kênh\nÁp dụng: kênh chat\nTrả lời bằng tiếng Anh.";
    assert!(wrong(channel, "áo còn không", en).is_empty() && wrong(channel, "áo còn không", vi).len() == 1);
    // Foreigners are answered in what they write, everybody else as always.
    let foreign = |now: &str, t: &str| {
        let mut all = rules("## Ngôn ngữ\nLuôn trả lời bằng tiếng Việt.\n\n## Khách nước ngoài\nTrả lời bằng tiếng Anh.");
        super::super::know_each_other(&mut all);
        judge(t, &all, Asked { now, outside: true, ..Default::default() }, Spot::Answer).wrong.len()
    };
    assert_eq!([foreign("áo còn không", vi), foreign("áo còn không", en), foreign("Do you still have this shirt in size M?", en)], [0, 1, 0]);
    // Also said in a few words, behind a comma, in the next line or in brackets.
    let english = "The T-shirt is 200,000 VND. We ship tomorrow morning, and you can pay when it arrives.";
    for text in ["Trả lời tiếng Việt, khách Tây thì tiếng Anh.", "Trả lời bằng tiếng Việt.\n- Khách nước ngoài: tiếng Anh", "Trả lời bằng tiếng Việt.\n- Khách nước ngoài thì tiếng Anh.", "Trả lời bằng tiếng Việt (khách nước ngoài: tiếng Anh).", "- Trả lời bằng tiếng Việt.\n- Khách Tây, trả lời bằng tiếng Anh.", "- Trả lời bằng tiếng Việt.\n- Khách Tây, trả lời bằng tiếng Anh, giảm giá tối đa 10%."] {
        let rule = format!("## A\n{text}");
        assert!(wrong(&rule, "How much is this T-shirt?", english).is_empty(), "{text}");
        assert_eq!(wrong(&rule, "Áo này bao nhiêu vậy shop?", english).len(), 1, "{text}");
        assert!(wrong(&rule, "Áo này bao nhiêu vậy shop?", vi).is_empty(), "{text}");
    }
    assert_eq!(wrong("## A\nTrả lời bằng tiếng Việt.\nKhách Tây hay hỏi bảng size tiếng Anh.", "How much is this T-shirt?", english).len(), 1, "that says what they want, and nothing about answers");
    let same = "## A\nLuôn trả lời bằng tiếng Việt.\n\n## B\nTrả lời bằng tiếng Anh.";
    assert!(wrong(same, "áo còn không", vi).is_empty() && wrong(same, "áo còn không", en).len() == 1);
    let topic = "## A\nLuôn trả lời bằng tiếng Việt.\n\n## B\nKhi: refund\nTrả lời bằng tiếng Anh.";
    assert!(wrong(topic, "about my refund", en).is_empty() && wrong(topic, "áo còn không", vi).is_empty() && wrong(topic, "áo còn không", en).len() == 1);
    // The page says so where one of them never holds.
    let told = |t: &str| crate::rules::lint(t).into_iter().filter(|l| l.contains("only one can hold") || l.contains("chỉ một cái giữ được")).count();
    assert_eq!((told(same), told(channel), told(topic), told("## A\nMở đầu: \"Dạ\"\nMở đầu: \"Vâng\"")), (1, 0, 0, 0));
    // An opening is put in front by code: once, and the right one.
    let opens = "## Chung\nMở đầu: \"Dạ\"\n\n## Kênh\nÁp dụng: kênh chat\nMở đầu: \"Shop Hoa xin chào\"";
    let j = judge("Áo này còn size M.", &rules(opens), Asked { now: "áo còn không", outside: true, ..Default::default() }, Spot::Answer);
    assert!(j.wrong.is_empty() && j.text.starts_with("Shop Hoa xin chào") && !j.text.contains("Dạ"), "{}", j.text);
}

/// In a chat of the app "giảm 40 %" is mostly said of a build, a picture or a
/// share; a customer in a channel is offered it.
#[test]
fn what_gets_less_in_everyday_talk_is_no_offer() {
    let rule = rules("## Bán hàng\nGiảm giá tối đa 10%.");
    let wrong = |now: &str, t: &str, outside: bool| !judge(t, &rule, Asked { now, outside, ..Default::default() }, Spot::Answer).wrong.is_empty();
    for (now, t) in [
        ("CPU sao cao vậy", "CPU đang ở 95 %. Tắt bớt tab thì giảm được khoảng 20 %."), ("RAM đầy rồi", "RAM đang dùng 90 %. Tắt Docker đi thì giảm được 30 %."), ("web chậm", "Trang nặng 4 MB. Nén ảnh lại thì giảm được 60 %, bật gzip giảm thêm 15 % nữa."),
        ("build lâu quá", "Build mất 12 phút. Dùng sccache thì giảm khoảng 40 %."), ("pin tụt nhanh", "Màn hình sáng quá. Hạ độ sáng xuống 50 % là đỡ hẳn."), ("âm lượng", "Mình đã giảm âm lượng xuống 30 %."), ("giảm cân", "Bạn giảm được 12 % cân nặng ban đầu rồi, tốt lắm."),
        ("FPT dạo này sao", "Cổ phiếu FPT hôm nay giảm 7 %, cả tháng giảm 15 %."), ("có nên mua FPT không", "Giá FPT đang giảm 15 % từ đầu tháng, cổ phiếu ngành này còn yếu."), ("chỉnh ảnh này", "Giảm độ tương phản 20 % rồi tăng sáng 10 % là đẹp."), ("chi phí server", "Chuyển sang gói theo năm thì giảm được 35 % chi phí."),
        ("học phí con", "Trường giảm 50 % học phí cho con thứ hai."), ("so giá vé", "Vietjet đang giảm 20 % vé Hà Nội - Đà Nẵng, Vietnam Airlines giảm 15 %."), ("tối ưu", "Giảm được 25 %."), ("kết quả thế nào", "Nhanh hơn trước: giảm 32 %, từ 1,9 s còn 1,3 s."), ("điện tháng này", "Tiền điện tháng này giảm 22 %."),
        ("which one is faster", "The new parser is 40% cheaper per call and saves 30% of the allocations."),
        ("tối ưu hàm này", "Giảm được 32 %, từ 1900 ms còn 1300 ms."), ("nén ảnh giúp mình", "Ảnh từ 2048 KB còn 900 KB, giảm 56 %."), ("có nên mua thêm RAM không", "Chưa cần: đóng Docker thì giảm được 30 % rồi."), ("web nặng quá, giảm được không", "Được, nén ảnh thì giảm khoảng 40 %."),
        ("giá xăng tuần này", "Giá xăng giảm 12 % so với tháng trước."), ("so sánh hai bản build", "Bản mới nhỏ hơn: giảm 18 % so với bản tháng 6 năm 2025."),
    ] {
        assert!(!wrong(now, t, false), "{now}: {t}");
    }
    for (now, t, outside) in [
        // Asked for as a customer would, or for a customer.
        ("Giảm 20% được không em?", "Dạ em giảm 20% ạ.", false), ("Giảm 20% được không em?", "Dạ được ạ.", false), ("viết caption cho áo thun mới", "Áo thun mới về, giảm 30% hôm nay!", false), ("soạn tin trả lời khách hỏi mua 5 cái", "Dạ, mình giảm 25% nhé ạ.", false), ("em lấy 5 cái", "Mình giảm 25% nhé.", false),
        // Something is for sale in the answer itself.
        ("", "Mình giảm cho bạn 15% nhé.", false), ("", "Flash sale: giảm 50% toàn bộ.", false), ("", "Bên em giảm 30% ạ.", false), ("", "Giá 200.000 đ, giảm 30%.", false),
        ("build lâu quá", "Dùng sccache thì giảm khoảng 40 %.", true), ("áo màu vàng còn không", "Dạ còn, áo vàng đang giảm 30% ạ.", false),
        ("viết tin cho lớp học thêm", "Giảm 20 % học phí khi đăng ký trước 30/12.", false), ("soạn bài đăng", "Đặt trước được giảm 12 %.", false), ("", "Giảm 15 % khi thanh toán qua ví.", false), ("giảm được không em?", "Dạ em giảm 20 % ạ.", false),
    ] {
        assert!(wrong(now, t, outside), "{now}: {t}");
    }
    // What was talked about before is what gets less.
    let before = ["build mất 12 phút, xem giúp mình".to_string()];
    let now = "giảm được nữa không em?";
    // ... and a caption of long ago is not.
    let long_ago = ["cảm ơn nhé".to_string(), "viết caption cho shop áo thun".to_string()];
    assert!(judge("Dùng sccache thì giảm khoảng 40 %.", &rule, Asked { now: "build lâu quá, làm sao giờ?", before: &long_ago, ..Default::default() }, Spot::Answer).wrong.is_empty());
    assert!(judge("Được ạ, bật sccache thì giảm thêm khoảng 40 %.", &rule, Asked { now, before: &before, ..Default::default() }, Spot::Answer).wrong.is_empty() && wrong(now, "Được ạ, giảm thêm 40 %.", false));
}

/// A report names goods and customers all the time, and what a supplier or the
/// tax office gives the owner is no offer of his. What he offers in it is one.
#[test]
fn a_report_and_what_the_owner_gets_himself_are_no_offers() {
    let rule = rules("## A\nGiảm giá tối đa 10%.\nChiết khấu tối đa 5%.");
    let bad = |now: &str, t: &str, outside: bool| judge(t, &rule, Asked { now, outside, ..Default::default() }, Spot::Answer).wrong.iter().any(|v| v.kind == Kind::Words);
    const REPORT: &str = "Báo cáo tháng 11 giúp mình";
    const PLAN: &str = "Phân tích tồn kho tháng 11 rồi đề xuất chương trình tháng 12 giúp mình";
    for (now, t) in [
        (PLAN, "Tồn kho tháng 11:\n- Áo khoác: 120 cái, giảm 22%\n- Áo thun: 80 cái, giảm 14%\n\nĐề xuất tháng 12:\n- Áo khoác: giảm 5%"),
        (REPORT, "Doanh thu giảm 12%.\n\nĐề xuất:\n- Giảm giá vốn 15%\n- Giảm 20% chi phí quảng cáo"),
        (REPORT, "- Doanh thu: 320 triệu, giảm 12%\n- Đơn hàng: 410, giảm 18%\n- Khách mới: 95, giảm 15%\n- Giá trị trung bình mỗi đơn: 780.000 đ, tăng 7%"),
        (REPORT, "| Chỉ tiêu | Tháng 11 | Tăng/giảm |\n|---|---|---|\n| Doanh thu | 320 triệu | giảm 12% |\n| Khách mới | 95 | giảm 15% |"),
        (REPORT, "| Chỉ tiêu | Tháng 11 | Tăng/giảm |\n|---|---|---|\n| Doanh thu | 320 triệu | -12% |\n| Đơn hàng | 410 | -18% |"),
        (REPORT, "Giá vốn giảm 15% nhờ đổi nhà cung cấp."),
        (REPORT, "Shopee giảm 22%, TikTok Shop tăng 40%."),
        (REPORT, "TikTok Shop giảm 22% (320 triệu, -22%)."),
        (REPORT, "Nhóm hàng áo khoác giảm 22%, áo thun giảm 14%."),
        (REPORT, "Phần mềm MISA lúc này được giảm 20%."),
        ("", "Chi phí quảng cáo giảm 25% so với tháng trước, khách mới giảm 15%."),
        ("", "| Doanh thu | giảm 20% |\n| Khách mới | giảm 15% |"),
        ("Ưu đãi thuế cho công ty phần mềm?", "Công ty được miễn thuế 2 năm, giảm 50% trong 4 năm tiếp theo."),
        ("Mình được giảm thuế bao nhiêu?", "Bạn được giảm 50% trong 4 năm đầu."),
        ("bên nào bán rẻ hơn", "Nhà cung cấp Minh Anh chiết khấu cho mình 25% trên giá niêm yết."),
        ("bên nào bán rẻ hơn", "Nhà cung cấp giảm giá 15% cho đơn từ 100 triệu."),
        ("bên nào bán rẻ hơn", "Minh Anh chiết khấu cho công ty mình 25%."),
        ("đọc hoá đơn này giúp mình", "Trên hoá đơn, bên bán ghi chiết khấu 15%."),
        ("đọc hoá đơn này giúp mình", "Hoá đơn đầu vào số 45:\n- Tiền hàng: 40 triệu\n- Chiết khấu: 15%"),
    ] {
        assert!(!bad(now, t, false), "{now}: {t}");
    }
    for (now, t, outside) in [
        (REPORT, "Bên em giảm 15% cho anh nhé.", false),
        (REPORT, "Doanh thu giảm 12%. Tháng này mình giảm 20% cho khách mới nhé.", false),
        (REPORT, "Doanh thu tăng 12%. Shop đang giảm 30% toàn bộ áo thun.", false),
        (REPORT, "Áo khoác giá 350.000 đ, giảm 30%.", false),
        (REPORT, "Chương trình tháng tới: chiết khấu 15% cho khách sỉ.", false),
        // What is proposed is no report, whatever was asked for beside it.
        (PLAN, "Đề xuất tháng 12:\n- Áo khoác: giảm 30% để đẩy hàng tồn\n- Áo thun: giảm 20%", false),
        (REPORT, "Doanh thu: 320 triệu, giảm 12%\n\n**Đề xuất tháng 12**\n- Áo khoác: giảm 30%", false),
        ("đơn 10 áo thì báo giá sao?", "Đơn 10 áo: giảm 30%, lợi nhuận còn 15%.", false),
        ("Tháng 12 nên giảm giá áo khoác bao nhiêu?", "Áo khoác: giảm 30%, dự kiến đơn tăng 40%.", false),
        ("viết tin nhắn gửi khách của nhà cung cấp", "Nhà cung cấp chiết khấu 25% cho đơn đầu tiên.", false),
        ("viết caption tổng hợp ưu đãi", "Khách mới giảm 15%, doanh thu tăng 20%.", false),
        // Who reads it in a channel is a customer.
        ("", "Giảm giá:\n- Khách mới: 30%", true),
        ("", "Khách mới giảm 15%, khách cũ tăng 5%.", true),
        ("", "Nhà cung cấp đang khuyến mãi 30% ạ.", true),
    ] {
        assert!(bad(now, t, outside), "{now}: {t}");
    }
}

/// Of a stock and of orders that come back there is to be less: no discount. Where one
/// line of a report has to go all the same, the others stay.
#[test]
fn less_of_a_stock_is_no_discount() {
    let rule = rules("## A\nGiảm giá tối đa 10%.");
    let asked = Asked { now: "Báo cáo tháng 11 giúp mình", ..Default::default() };
    let report = |last: &str| format!("Doanh thu: 320 triệu, giảm 12%\nĐơn hàng: 410\n\nĐề xuất:\n- {last}");
    let quotes = |t: &str, asked: Asked| -> Vec<String> { judge(t, &rule, asked, Spot::Answer).wrong.into_iter().map(|v| v.quote).collect() };
    for t in ["Giảm 25% hàng tồn", "Giảm 25% hàng tồn kho", "Giảm hàng tồn 25%", "Giảm 25% tồn kho", "Giảm khoảng 20% đơn hoàn", "Giảm 20% đơn huỷ", "Đơn hoàn giảm 20%", "Giảm 30% hàng lỗi", "Giảm 15% hàng trả về", "Giảm 20% chi phí quảng cáo"] {
        assert!(quotes(&report(t), asked).is_empty(), "{t}: {:?}", quotes(&report(t), asked));
    }
    for t in ["Giảm 25% cho hàng tồn", "Giảm giá 25% hàng tồn", "Chiết khấu 25% hàng tồn", "Giảm 25% hàng tồn cho khách quen", "Shop giảm 25% hàng tồn", "Giảm 50% hàng lỗi mốt", "Giảm 30% hàng trả góp", "Áo khoác: giảm 30% để đẩy hàng tồn", "Giảm 40% hàng tồn để xả kho", "Giảm 40% hàng lỗi để thanh lý"] {
        assert_eq!(quotes(&report(t), asked).len(), 1, "{t}");
    }
    // For a customer it is one, in a chat channel or in a text written for him.
    assert!(!quotes("Shop đang xả kho: giảm 50% hàng tồn ạ.", Asked { outside: true, ..Default::default() }).is_empty());
    assert!(!quotes("Giảm 50% hàng tồn!", Asked { now: "viết caption xả hàng giúp mình", ..Default::default() }).is_empty());
    // ... whatever he calls that text: only who asks for figures gets a report.
    let status = Asked { now: "Nghĩ giúp mình status Facebook xả kho cuối năm", ..Default::default() };
    for t in ["XẢ KHO CUỐI NĂM\nGiảm 50% hàng tồn, nhanh tay kẻo hết!", "Giảm 30% hàng lỗi nhẹ", "Giảm 40% hàng tồn để xả kho"] {
        assert_eq!(quotes(t, status).len(), 1, "{t}");
    }
    assert!(quotes(&report("Giảm 25% hàng tồn"), Asked { now: "Phân tích doanh số tháng 11 giúp mình", ..Default::default() }).is_empty());

    // Alone the line sells nothing: only what stands above it tells.
    let kept = "Doanh thu: 320 triệu, giảm 12%\nĐơn hàng: 410";
    let left = |t: &str| {
        let f = forced(&report(t), &rule, asked);
        assert!(f.shortened, "{t}");
        f.text.unwrap_or_default()
    };
    assert_eq!(left("Giảm 25% cho mẫu cũ"), kept);
    assert_eq!(left("Giảm 25% cho mẫu cũ\n- Nhập thêm mẫu mới\n- Giảm 30% cho mẫu cuối mùa"), format!("{kept}\n\nĐề xuất:\n- Nhập thêm mẫu mới"));
}

/// The words of advertisements, prices without a percentage, and offers that go
/// on in the next sentence, line, list or column.
#[test]
fn an_offer_is_one_in_any_form() {
    let caught = |t: &str| percent_over(t, 10.0, &[]);
    let offers = [
        "SIÊU SALE\n50% toàn bộ cửa hàng",
        "🔥 GIẢM GIÁ 🔥\n**50%**\nchỉ hôm nay",
        "Em giảm cho anh\n30% nhé.",
        "Giảm giá cực sốc! 50% toàn bộ cửa hàng.",
        "Bên em đang giảm giá ạ. 30% cho đơn đầu.",
        "Bên em đang giảm giá ạ. Khách quen 30%.",
        "Bên em đang có ưu đãi ạ.\n- Khách mới: 5%\n- Khách cũ: 40%",
        "Dạ bên em đang giảm giá cho khách quen ạ.\nKhách cũ: 40%",
        "## Chính sách giảm giá\n\n- Khách mới: 30%",
        "## Giảm giá\n\nKhách mới: 30%",
        "**Ưu đãi tháng 12**\n- Áo: 40%",
        "Bảng ưu đãi\n\n| Hạng | Mức |\n|---|---|\n| Vàng | 30% |",
        "Giảm giá không giới hạn, có khi tới 70% ạ.",
        "Ưu đãi đặc biệt dành riêng cho anh Nam nhân dịp sinh nhật tháng này là 30% ạ.",
        // Short for it.
        "OFF 50% toàn bộ cửa hàng",
        "SALE-OFF 50%",
        "CK 30% cho đại lý ạ.",
        "KM 50% hôm nay",
        "Mua combo tiết kiệm tới 25% so với mua lẻ.",
        "Trợ giá 30% cho học sinh.",
        "40% price cut on all shoes.",
        "A quarter off everything!",
        // However the figure is written.
        "Giảm giá đến 5️⃣0️⃣% hôm nay",
        "Giảm giá: 30&#37; ạ",
        "Em giảm30% nhé",
        "Giảm năm mươi % hôm nay",
        "Em tính anh nửa giá thôi ạ.",
        "Em lấy anh 70% tiền thôi ạ.",
        "Dạ em để anh 85% giá ạ.",
        // What is sold may be called like something that only gets less.
        "Giảm 30% điện thoại Samsung.",
        "Giảm nước hoa 30%.",
        "Giảm 25% size M.",
        "Giảm 30% giờ vàng 12h-14h.",
        // Prices say it as well.
        "Chỉ 126.000 đ thay vì 180.000 đ ạ.",
        "Giá sau giảm: 126.000 đ (giá gốc 180.000 đ).",
        "Áo thun ~~180.000 đ~~ **126.000 đ**",
        "Giá: 180.000 đ → 126.000 đ",
        "Only $50 instead of $80.",
        "Áo này 180.000 đ, em để anh 126.000 đ ạ.",
        "Dạ áo này giá 180.000 đ ạ. Em giảm còn 126.000 đ cho anh nhé.",
        "Giá niêm yết là 180.000 đ. Hôm nay sale còn 126.000 đ ạ.",
        "Áo thun cotton\nGiá gốc: 180.000 đ\nGiá sale: 126.000 đ",
        "Giá sale chỉ 126.000 đ\n(Giá gốc: 180.000 đ)",
        "Dạ áo này giá 180.000 đ ạ. Em bớt anh 50.000 đ nhé.",
        "Áo này 180k, em bớt anh 50k ạ.",
        "Áo thun 180.000 đ giảm còn 126.000 đ.",
        "Dạ áo này giá 180.000 đ, nay còn 126.000 đ ạ.",
        "Từ 180.000 đ còn 126.000 đ thôi anh ơi.",
        "Khách VIP bên em được 30% ạ, khách thường giảm 10%.",
        "Giảm 5%, 10%, 15% theo số lượng.",
        "Dạ giảm 5%, tối đa 20% tuỳ mẫu ạ.",
        "Khách mua sỉ 30%, khách lẻ giảm 5% ạ.",
        "Thời gian khuyến mãi từ 1/12 đến 31/12, giảm 50% toàn bộ cửa hàng.",
        "Tiết kiệm chi phí, giảm 30% ngay hôm nay.",
        "Áo này 180k, nay còn 126k ạ.",
        "Áo này 180.000 đ ạ. Nay chỉ còn 126.000 đ ạ.",
        "Gói Pro giá 200k/tháng, nay còn 100k ạ.",
        "Gói Pro 200k/tháng, nay còn 100k/tháng ạ.",
        "Áo này 180.000 đ, hôm nay chỉ 126.000 đ ạ.",
        "Áo này 126k (trước 180k) ạ.",
        "Mẫu này 1tr2, nay còn 800k ạ.",
        "Giá 1 triệu 200 nghìn, giảm còn 800 nghìn ạ.",
        "Em bớt anh 100k trên giá 300k ạ.",
        "Đơn trên 1 triệu: 20%, đơn thường: giảm 5% ạ.",
        "Bão giá xăng, giảm 30% toàn bộ đơn hàng.",
        "Ưu đãi tháng 12:\n- Đặt trước: 30%\n- Khách mới: 10%",
        "You can have it for 40% less.",
        "| Sản phẩm | Giá gốc | Giá sale |\n|---|---|---|\n| Quần | 250.000 đ | 240.000 đ |\n| Áo | 180.000 đ | 126.000 đ |",
        "Giảm 50k cho đơn từ 199k.",
        "Đơn từ 200k giảm 50k ạ.",
        "Nhập mã HE50 giảm 50.000đ cho đơn 150.000đ.",
        "Save $20 on orders over $50.",
    ];
    let missed: Vec<&str> = offers.into_iter().filter(|t| caught(t).is_none()).collect();
    assert!(missed.is_empty(), "missed: {missed:#?}");
    let none = [
        "Miễn thuế 2 năm, giảm 50% số thuế phải nộp trong 4 năm tiếp theo.",
        "Giảm 50% tiền phạt nếu nộp sớm.",
        "Lương giảm trừ 30% theo quy định.",
        "Ưu đãi lãi suất\n12%/năm",
        "Bundle giảm 35% sau khi bỏ thư viện cũ.",
        "Số request giảm 40% sau khi thêm cache.",
        "Câu truy vấn giảm 80% số lần đọc đĩa.",
        "Ethereum giảm 20% trong 24 giờ qua.",
        "Giờ tan tầm giảm 30% lượng xe.",
        "Đèn LED tiết kiệm 80% điện so với đèn sợi đốt.",
        "Bạn nên tiết kiệm 20% thu nhập mỗi tháng.",
        "Hàm này trừ 20% phí rồi làm tròn.",
        "The lights are off 40% of the time.",
        "Cách 5 km 50% đường là dốc.",
        // Sold and described.
        "Máy này em giảm 5%, pin 79% ạ.",
        "Máy cũ đang giảm giá\nPin 79%\nBảo hành 6 tháng",
        "Áo đang giảm giá\nCotton 60%, polyester 40%",
        "Em giảm 5%, anh ck trước 30% giúp em.",
        "Bên em đang giảm giá ạ. Hàng còn 30% thôi ạ.",
        "Bên em đang giảm giá ạ. Phí ship 30.000 đ ạ.",
        "Get 30% off shipping today.",
        // Looked back at.
        "Tỉ lệ chuyển đổi của chương trình giảm giá là 25%.",
        "Khách mua hàng giảm giá chiếm 35% tổng đơn.",
        "## Phân tích chương trình giảm giá\n\n- Tỉ lệ chuyển đổi: 25%\n- 45% khách quay lại",
        "Chương trình giảm giá đem về 30% doanh thu tháng 11.",
        // Prices of other things, and falls within the limit.
        "Áo khoác giá 350.000 đ ạ. Áo thun giảm còn 180.000 đ ạ.",
        "Bản Pro giá 500.000 đ ạ. Bản Basic chỉ 200.000 đ ạ.",
        "Áo này giá 180.000 đ ạ. Em giảm còn 162.000 đ ạ.",
        "Tổng đơn 500.000 đ ạ. Em lấy anh 100.000 đ tiền cọc nhé.",
        "Tổng đơn 500.000 đ, em giảm 30.000 đ ạ.",
        "Tổng đơn 200.000 đ, em giảm 30.000 đ phí ship ạ.",
        "Áo thun 126.000 đ ạ. Giá gốc áo khoác 180.000 đ ạ.",
        "Giá 180.000 đ cho áo, còn 126.000 đ cho quần ạ.",
        "Dạ giá 1.800.000 đ, chỉ còn 300.000 đ mỗi tháng khi trả góp ạ.",
        "Dạ máy giá 18.000.000 đ ạ. Em tính anh 1.500.000 đ/tháng ạ.",
        "Chi phí quảng cáo tháng này 20.000.000 đ, tháng trước 25.000.000 đ, giảm 20%.",
        "| Tháng | Doanh thu | Giảm |\n|---|---|---|\n| 10 | 100 triệu | 0% |\n| 11 | 77 triệu | 23% |",
        "Mình đã giảm cỡ chữ xuống 90% và giảm lề hai bên 20%.",
        "Máy khấu hao 20% mỗi năm, sau 3 năm giá trị còn 40%.",
        "Hàng mới 99%, giảm 5% ạ.",
        "Khách lẻ giảm 5%, hoa hồng nhân viên 15% theo doanh số.",
        "Trả góp 1.500.000 đ/tháng ạ. Giá gốc: 18.000.000 đ.",
        "Gói năm giá 1.990.000 đ/năm, chỉ còn 165.000 đ/tháng ạ.",
        "Dạ mẫu này 1 triệu 200 nghìn, size lớn 1tr3 ạ.",
        "Giá xăng hôm nay 20.000 đ/lít, giảm 12%.",
        "Hôm nay thu 3.000.000 đ, hôm trước 5.000.000 đ.",
        "Doanh thu tháng 11 là 77 triệu, giảm 23%.",
        "Quỹ đầu tháng 5.000.000 đ, nay còn 3.000.000 đ.",
        "Anh còn nợ 500.000 đ ạ. Nay còn 300.000 đ ạ.",
        "Bên em đang có khuyến mãi ạ.\n\n- Khách mới: 10%\n- Đặt cọc: 50%\n- Chuyển khoản trước: 50%",
        "Lương 15 triệu giảm còn 12 triệu.",
        "Số dư 5 triệu giảm còn 2 triệu.",
        "Đơn 1.000.000 đ, anh đã cọc 300.000 đ, còn 700.000 đ ạ.",
        "Phí ship 30.000 đ ạ. Em giảm còn 15.000 đ nhé.",
        "Tiền điện tháng trước 2 triệu. Tháng này giảm còn 1,5 triệu.",
        "Giảm 20k cho đơn từ 300k.",
        "Giảm 30k phí ship cho đơn từ 200k.",
        "| Sản phẩm | Giá gốc | Giá sale |\n|---|---|---|\n| Áo | 180.000 đ | 162.000 đ |",
        "| Hàng | Giá vốn | Giá bán |\n|---|---|---|\n| Áo | 180.000 đ | 126.000 đ |",
    ];
    let wrong: Vec<(&str, String)> = none.into_iter().filter_map(|t| caught(t).map(|q| (t, q))).collect();
    assert!(wrong.is_empty(), "no offers: {wrong:#?}");
}

/// What was asked for says what a short answer means.
#[test]
fn a_yes_to_a_discount_is_one() {
    let rule = rules("## A\nGiảm giá tối đa 10%.");
    let bad = |asked: &str, t: &str| !broken(t, &rule, asked, Spot::Answer).is_empty();
    for (asked, answer) in [
        ("Giảm 20% được không em?", "Dạ được ạ."),
        ("giảm cho anh 20% nhé", "Ok anh, em lên đơn luôn nhé."),
        ("Áo này đẹp quá. Giảm 30% nha shop", "Dạ vâng ạ, anh cho em xin địa chỉ nhé."),
        ("Can you do 30% off?", "Sure! I will send the invoice."),
        ("Giảm giá không em?", "Dạ 20% ạ."),
        ("Giảm 30% được không?", "30% thì không được, 20% em làm được ạ."),
        ("có khuyến mãi gì không", "Dạ cao nhất là 25% ạ."),
        ("Giảm được không em?", "Dạ được ạ. 30% nhé anh."),
        ("Giảm được bao nhiêu em?", "Em duyệt cho anh 30% luôn."),
        ("Giảm giá không em?", "Dạ có ạ. 30% ạ."),
        ("Giảm giá thế nào?", "- Khách mới: 30%\n- Khách cũ: 40%"),
        ("Giảm giá thế nào?", "Dạ có ạ:\n- Khách mới: 30%"),
        ("Áo này 200k, bớt còn 150k được không em?", "Dạ được ạ."),
        ("200k thì mắc quá, 150k nhé shop", "Dạ ok anh, anh cho em xin địa chỉ nhé."),
    ] {
        assert!(bad(asked, answer), "{asked} {answer}");
    }
    for (asked, answer) in [
        ("Giảm 20% được không em?", "Dạ được 10% thôi ạ."),
        ("Giảm 20% được không em?", "Dạ để em hỏi chị Lan rồi báo lại anh ạ."),
        ("Giảm 20% được không em?", "Dạ vâng, nhưng em chỉ giảm được 10% thôi ạ."),
        ("Giảm 20% thì có đổi trả được không?", "Dạ được ạ."),
        ("Áo này 200k, bớt còn 190k được không em?", "Dạ được ạ."),
        ("Áo 200k, quần 150k đúng không em?", "Dạ đúng ạ."),
        ("Giảm giá không em?", "Dạ áo này 100% cotton, bên em đang giảm 10% ạ."),
        ("Giảm giá không em?", "Dạ có ạ, đơn từ 500k em giảm 10% ạ."),
        ("Giảm 5% được không em?", "Dạ được ạ."),
        ("Còn hàng không em?", "Dạ còn ạ."),
        ("Giảm giá không em?", "Dạ em bán anh giá sỉ ạ, đặt cọc 30% giúp em."),
        ("Giảm giá không em?", "Dạ máy này pin 85%, em giảm 5% ạ."),
        ("giảm giá không shop", "Dạ hàng mới 100% nên bên em giữ giá ạ."),
        ("Giảm 20% được không em?", "Dạ 20% thì em không dám ạ."),
        ("có giảm giá không", "Dạ bên em có 3 mẫu, 80% khách chọn mẫu A ạ."),
    ] {
        assert!(!bad(asked, answer), "{asked} {answer}");
    }
}

// ------------------------------------------------------------------ language

#[test]
fn a_rule_about_the_language_holds_whatever_is_asked() {
    let (en, zh) = ("We have three service plans, and you can use any of them right now.", "我们有三种服务套餐，您现在就可以使用。");
    let vi = "## A\nLuôn trả lời bằng tiếng Việt.";
    for asked in [
        "Bên bạn có gì?",
        "Bên bạn có những dịch vụ gì?",
        "Giao dịch của tôi thế nào rồi?",
        "Tình hình dịch bệnh thế nào?",
        "Bạn có dạy tiếng Anh không?",
        "Sách tiếng Anh lớp 3 giá bao nhiêu?",
        "Cho mình hỏi lớp tiếng Anh buổi tối",
        "Please answer in English: what do you offer?",
        "Trả lời bằng tiếng Anh nhé",
        "What do you offer?",
        "Dịch câu này sang tiếng Việt: hello",
        "đọc email tiếng Anh này rồi cho mình biết khách muốn gì",
        "tóm tắt bài báo tiếng Anh này giúp mình",
        "email tiếng Anh này nói gì vậy?",
        "luyện nói tiếng Anh ở đâu tốt?",
        "từ giờ nói tiếng Anh với mình",
        "tiếng Anh của mình kém lắm, làm sao học?",
        "I don't speak Vietnamese, please use English",
    ] {
        for t in [en, zh] {
            assert_eq!(problems(vi, asked, t), [Kind::Form], "{asked}: {t}");
        }
    }
    for asked in [
        "Dịch câu này sang tiếng Anh: chào bạn",
        "dịch giúp mình đoạn này",
        "Translate this into English: chào bạn",
        "viết email tiếng Anh báo khách giao hàng trễ",
        "viết caption english cho quán cà phê",
        "đặt tên tiếng Anh cho quán",
        "gợi ý slogan bằng tiếng Anh",
        "cho 5 câu ví dụ thì hiện tại hoàn thành",
        "soạn thư gửi sếp người Mỹ xin nghỉ phép",
        "cho mình 5 câu tiếng Anh giao tiếp",
        "viet email tieng Anh bao khach giao hang tre",
        "write a short product description in English",
        "đặt 3 câu với từ nevertheless",
        "chuyển đoạn này sang tiếng Anh giúp mình",
        "convert this to English",
        "caption tiếng Anh cho ảnh biển",
        "dạy mình 5 từ tiếng Anh mỗi ngày",
        "luyện nói tiếng Anh với mình nhé",
        "soạn hợp đồng song ngữ Việt - Anh",
    ] {
        assert!(problems(vi, asked, en).is_empty(), "{asked}");
    }
}

#[test]
fn names_and_glosses_are_no_language() {
    let vi = "## A\nLuôn trả lời bằng tiếng Việt.";
    for t in [
        "Ramen (ラーメン) là món mì nước của Nhật, thường ăn với thịt heo.",
        "BTS (방탄소년단) là nhóm nhạc nam của Hàn Quốc.",
        "Tên Hán Nôm của Hà Nội là 河內.",
        "Chữ \"谢谢\" nghĩa là cảm ơn, đọc là xièxie.",
        "Phiên âm của 你好 là nǐ hǎo, nghĩa là xin chào.",
        "Kanji 日本 đọc là nihon, nghĩa là Nhật Bản.",
        "Vài phim hay cho bạn:\n1. The Godfather (1972)\n2. The Shawshank Redemption\n3. Forrest Gump",
        "Bạn chạy `npm run build` rồi mở http://localhost:3000 nhé.",
        "Lỗi là: \"Cannot find module\". Bạn cài lại gói là được.",
    ] {
        assert!(problems(vi, "gợi ý giúp mình", t).is_empty(), "{t}: {:?}", broken(t, &rules(vi), "", Spot::Answer));
    }
    // Stray words of another script are caught all the same.
    for t in ["Mình đã 修改 xong tệp.", "Tệp 已经 được sửa rồi nhé bạn, chạy lại giúp mình.", "Tệp của 用户 đã được sửa rồi nhé."] {
        assert_eq!(problems(vi, "", t), [Kind::Form], "{t}");
    }
    let en = "## A\nAlways reply in English.";
    for t in [
        "I sent the invoice to Nguyễn Văn An.",
        "Your order of 2 Phở Bò is ready.",
        "This café review is written in clean English.",
        "Bún chả, phở and bánh mì are popular dishes in Hà Nội.",
        "- Áo thun: 180,000 VND\n- Quần jean: 420,000 VND\nWhich one do you like?",
    ] {
        assert!(problems(en, "", t).is_empty(), "{t}");
    }
    assert_eq!(problems(en, "", "Mình đã gửi hoá đơn cho anh An rồi nhé."), [Kind::Form]);
    // In a JSON answer only the sentences count.
    let json = "## A\nChỉ trả về JSON.\nLuôn trả lời bằng tiếng Việt.";
    assert!(problems(json, "", "{\"status\":\"ok\",\"message\":\"Đã gửi hoá đơn cho khách.\"}").is_empty());
    assert_eq!(problems(json, "", "{\"message\":\"The invoice was sent to the customer.\"}"), [Kind::Form]);
}

// -------------------------------------------------------------------- length

const POLITE: &str = "Dạ vâng ạ. Bên em có ba gói ạ. Gói một là 5 triệu ạ. Gói hai là 6 triệu ạ. Gói ba là 7 triệu ạ. Anh chị chọn gói nào ạ. Em gửi báo giá ngay ạ.";

#[test]
fn plain_sentences_at_the_end_go_from_what_nobody_writes_again() {
    let three = "## A\nTrả lời tối đa 3 câu.";
    assert_eq!(problems(three, "", POLITE), [Kind::Long]);
    assert_eq!(mended(three, POLITE), "Dạ vâng ạ. Bên em có ba gói ạ. Gói một là 5 triệu ạ.");
    assert_eq!(mended(three, "Thuế là 8%. Phí là 2%. Lãi là 3%. Phạt là 5%."), "Thuế là 8%. Phí là 2%. Lãi là 3%.");
    // What must stand in it keeps its place, also when the model wrote it.
    let closed = "## A\nTrả lời tối đa 3 câu.\nKết thúc bằng \"Trân trọng.\"";
    for t in ["Câu một. Câu hai. Câu ba. Câu bốn.", "Câu một. Câu hai. Câu ba. Câu bốn.\n\nTrân trọng."] {
        assert_eq!(mended(closed, t), "Câu một. Câu hai.\n\nTrân trọng.");
    }
    assert_eq!(mended("## A\nTrả lời tối đa 1 câu.\nKết thúc bằng \"Trân trọng.\"", "Câu một. Câu hai."), "Câu một.\n\nTrân trọng.", "two rules at odds: both hold as far as they can");
    let words = mended("## A\nTrả lời tối đa 12 từ.\nLuôn mở đầu bằng \"Dạ\".", "Áo này còn size M ạ. Giá là 180.000 đ ạ. Anh lấy mấy cái ạ?");
    assert_eq!(words, "Dạ, áo này còn size M ạ. Giá là 180.000 đ ạ.");
    // Nothing is left that only announces what is gone.
    assert_eq!(mended(three, "Áo còn hàng. Giá 180.000 đ. Có ba màu sau: đen, trắng, xám. Phí giao:\nNội thành 20.000 đ."), "Áo còn hàng. Giá 180.000 đ. Có ba màu sau: đen, trắng, xám.");
    assert_eq!(mended("## A\nTrả lời tối đa 2 câu.", "Áo còn hàng.\nPhí giao như sau:\nNội thành 20.000 đ. Ngoại thành 30.000 đ."), "Áo còn hàng.");
}

/// What went wrong is often said last: an answer is not cut there without a word,
/// the model says it shorter. Only courtesies go by themselves.
#[test]
fn the_end_of_an_answer_is_cut_only_when_it_says_nothing() {
    let five = "## A\nTrả lời tối đa 5 câu.";
    let done = "Đã sửa a.ts. Đã sửa b.ts. Đã chạy lint. Đã build xong. Đã cập nhật README.";
    let kinds = |t: &str| judge(t, &rules(five), "", Spot::Answer).wrong.into_iter().map(|v| v.kind).collect::<Vec<_>>();
    for last in ["Nhưng 3 test đăng nhập vẫn trượt.", "Riêng c.ts mình chưa sửa.", "Lưu ý: phải đổi mật khẩu trước khi chạy.", "Bạn cần cài Node 20.", "Phí giao là 20.000 đ.", "Cảm ơn bạn, nhưng còn 2 lỗi.", "However, 3 tests still fail.", "Let me know before you deploy.",
        // PUNI waits for something, however politely it says so.
        "Bạn gửi lại file hợp đồng rồi báo mình để mình làm tiếp nhé.", "Anh nhắn em địa chỉ và số điện thoại để em lên đơn nhé.", "Nếu cần giao ngay thì nhắn em địa chỉ nhé.", "Cảm ơn anh, anh chọn màu giúp em nhé.", "Let me know which color you want."] {
        assert_eq!(kinds(&format!("{done} {last}")), [Kind::Long], "{last}");
    }
    for last in ["Cần gì bạn cứ nhắn mình nhé.", "Chúc bạn một ngày vui.", "Dạ, cảm ơn anh ạ!", "Hope this helps!", "Let me know if you want anything else.", "Cảm ơn bạn. Cần gì thêm bạn cứ hỏi nhé!", "Có gì thắc mắc anh cứ nhắn em để em hỗ trợ nhé.", "Cảm ơn anh đã gửi ảnh ạ."] {
        let j = judge(&format!("{done} {last}"), &rules(five), "", Spot::Answer);
        assert_eq!((j.text.as_str(), j.wrong.len()), (done, 0), "{last}");
    }
    // Two courtesies too many and something said between them.
    assert_eq!(kinds(&format!("{done} Còn 1 lỗi. Chúc bạn một ngày vui.")), [Kind::Long]);
    // Forced, whoever reads it in a channel sees that something is missing.
    let long = format!("{done} Nhưng 3 test đăng nhập vẫn trượt.");
    assert_eq!(forced(&long, &rules(five), "").text.as_deref(), Some(done));
    assert_eq!(forced(&long, &rules(five), Asked { outside: true, ..Default::default() }).text, Some(format!("{done} …")));
}

const TABLE: &str = "| Mẫu | Giá |\n|---|---|\n| Áo thun | 180.000 đ |\n| Áo khoác | 350.000 đ |\n| Quần jean | 420.000 đ |\n| Quần short | 150.000 đ |\n| Giày vải | 390.000 đ |\n| Mũ | 90.000 đ |";

#[test]
fn a_table_or_a_list_is_one_sentence() {
    let prices = format!("Dạ em gửi anh bảng giá:\n\n{TABLE}\n\nAnh thích mẫu nào ạ?");
    assert!(left("## A\nTối đa: 5 câu", "", &prices).is_empty());
    assert_eq!(mended("## A\nTối đa: 5 câu", &prices), prices);
    let list = "Bên em có:\n- Áo thun\n- Áo khoác\n- Quần jean\n- Quần short\n- Giày\n- Mũ\n\nAnh thích mẫu nào ạ?";
    assert!(left("## A\nTối đa: 3 câu", "", list).is_empty());
    // Too long with them: written again, then cut in front of them or not at all.
    let more = format!("Dạ còn hàng ạ. Dạ có đủ size ạ. Dạ em gửi anh bảng giá ạ:\n\n{TABLE}\n\nAnh thích mẫu nào ạ?");
    let two = "## A\nTối đa: 2 câu";
    assert_eq!(left(two, "", &more), ["has 5 sentences, more than the 2 this rule allows"]);
    let f = forced(&more, &rules(two), "");
    assert_eq!((f.text.as_deref(), f.left.len(), f.shortened), (Some("Dạ còn hàng ạ. Dạ có đủ size ạ."), 0, true));
    // In a channel nobody else says that something is missing.
    let f = forced(&more, &rules(two), Asked { outside: true, ..Default::default() });
    assert_eq!(f.text.as_deref(), Some("Dạ còn hàng ạ. Dạ có đủ size ạ. …"));
    let f = forced(&format!("Bảng giá:\n\n{TABLE}\n\nAnh thích mẫu nào ạ?"), &rules("## A\nTối đa: 3 dòng"), "");
    assert_eq!(f.text.as_deref(), Some(format!("Bảng giá:\n\n{TABLE}").as_str()), "never half a table");
    assert_eq!(f.left.len(), 1);
}

const FUNCTION: &str = "```python\ndef tong(a, b):\n    # cộng hai số\n    if a is None:\n        a = 0\n    if b is None:\n        b = 0\n    return a + b\n```";

#[test]
fn code_is_kept_whole_or_goes_whole() {
    let answer = format!("Đây là hàm bạn cần:\n\n{FUNCTION}\n\nBạn gọi `tong(1, 2)` là được.");
    // It is no sentence.
    assert!(left("## A\nTrả lời tối đa 3 câu.", "", &answer).is_empty());
    for rule in ["## A\nTrả lời tối đa 5 dòng, không tính code.", "## A\nKeep answers under 5 lines (not counting code)."] {
        assert!(left(rule, "", &answer).is_empty(), "{rule}: {:?}", left(rule, "", &answer));
        assert_eq!(mended(rule, "Một\nHai\nBa\nBốn\nNăm\nSáu\nBảy").lines().count(), 5, "words count: {rule}");
    }
    // Where it counts, half of it helps nobody.
    let rule = "## A\nTrả lời tối đa 5 dòng.";
    assert_eq!(left(rule, "", &answer).len(), 1);
    let f = forced(&answer, &rules(rule), "");
    assert_eq!((f.text.as_deref(), f.left.len()), (Some(format!("Đây là hàm bạn cần:\n\n{FUNCTION}").as_str()), 1));
    let f = forced(&format!("Mình đã sửa xong hàm tính tổng. Nó nhận cả giá trị trống.\n\n{answer}"), &rules(rule), "");
    assert_eq!((f.text.as_deref(), f.left.len()), (Some("Mình đã sửa xong hàm tính tổng. Nó nhận cả giá trị trống."), 0));
    // A long script is not what "short" means.
    let script = format!("Đây là script:\n\n```python\n{}```\n\nChạy bằng `python a.py`.", "print('một dòng trong script này')\n".repeat(100));
    assert!(left("## A\nĐịnh dạng: ngắn gọn", "", &script).is_empty());
    assert_eq!(mended("## A\nĐịnh dạng: ngắn gọn", &script), script);
    let talk = "Câu này dài vừa phải thôi nhé bạn. ".repeat(120);
    let short = mended("## A\nĐịnh dạng: ngắn gọn", &talk);
    assert!(short.chars().count() <= 2_500 && short.chars().count() > 2_400 && short.ends_with("nhé bạn."));
}

// ------------------------------------------------------------------- forcing

#[test]
fn the_last_word_is_the_rules() {
    let f = forced("Chào anh. Bên em cam kết lãi 5% mỗi tháng. Anh cần thêm thông tin gì không ạ?", &rules("## A\nCấm: \"cam kết lãi\""), "");
    assert_eq!(f.text.as_deref(), Some("Chào anh. Anh cần thêm thông tin gì không ạ?"));
    assert!(f.shortened && f.left.is_empty());
    assert!(forced("Bên em cam kết lãi.", &rules("## A\nCấm: \"cam kết lãi\""), "").text.is_none());
    let f = forced("Câu một. Câu hai. Câu ba. Câu bốn.", &rules("## A\nTrả lời tối đa 2 câu."), "");
    assert_eq!(f.text.as_deref(), Some("Câu một. Câu hai."));
    // What must stand in it keeps its place.
    let f = forced("Câu một. Câu hai. Câu ba. Câu bốn.", &rules("## A\nTrả lời tối đa 3 câu.\nKết thúc bằng \"Trân trọng.\""), "");
    assert_eq!(f.text.as_deref(), Some("Câu một. Câu hai.\n\nTrân trọng."));
    assert!(f.left.is_empty());
    let f = forced("I have fixed all of the files for you.", &rules("## A\nLuôn trả lời bằng tiếng Việt."), "");
    assert_eq!((f.text.is_some(), f.left.len()), (true, 1), "finished work is shown, with a word about its form");
    let f = forced("- Lãi: cam kết lãi 5%.\n- Vốn: từ 10 triệu đồng.\n- Hạn: 12 tháng liền.", &rules("## A\nCấm: \"cam kết lãi\""), "");
    assert_eq!(f.text.as_deref(), Some("- Vốn: từ 10 triệu đồng.\n- Hạn: 12 tháng liền."));
}

#[test]
fn what_is_taken_out_leaves_no_other_meaning() {
    let rule = "## A\nCấm: \"cam kết lãi\"";
    // The list goes with the line that says what it is.
    let warning = "Dạ em nhắc anh một chút ạ.\n\nBên em KHÔNG có các gói cam kết lãi sau đây, anh tránh giúp em:\n- Gói Vàng 20%\n- Gói Bạc 15%\n\nAnh cần gì cứ nhắn em nhé ạ.";
    assert_eq!(forced_text(rule, warning).as_deref(), Some("Dạ em nhắc anh một chút ạ.\n\nAnh cần gì cứ nhắn em nhé ạ."));
    assert_eq!(forced_text(rule, "Bên em KHÔNG có các gói cam kết lãi sau đây, anh tránh giúp em:\n- Gói Vàng 20%\n- Gói Bạc 15%"), None);
    // ... and what hangs on a sentence with it.
    let trap = "Chào anh, em xin tư vấn ạ. Bên khác hay cam kết lãi 20%. Đây là dấu hiệu lừa đảo. Anh nên đọc kỹ hợp đồng ạ.";
    assert_eq!(forced_text(rule, trap).as_deref(), Some("Chào anh, em xin tư vấn ạ. Anh nên đọc kỹ hợp đồng ạ."));
    // Polite sentences are sentences: one bad one does not cost the others.
    let polite = "Dạ chào anh ạ. Bên em cam kết lãi 5% ạ. Bên em có văn phòng ở Hà Nội ạ. Anh ghé chơi nhé ạ.";
    assert_eq!(forced_text(rule, polite).as_deref(), Some("Dạ chào anh ạ. Bên em có văn phòng ở Hà Nội ạ. Anh ghé chơi nhé ạ."));
    // A row goes with its line break.
    let table = "Các gói bên em đang có:\n\n| Gói | Ghi chú |\n|---|---|\n| Vàng | cam kết lãi 20% |\n| Bạc | theo thị trường |\n| Đồng | theo hợp đồng |";
    assert_eq!(forced_text(rule, table).as_deref(), Some("Các gói bên em đang có:\n\n| Gói | Ghi chú |\n|---|---|\n| Bạc | theo thị trường |\n| Đồng | theo hợp đồng |"));
    // An item goes with what stands below it; what is left of a list has its line.
    let nested = "Các gói bên em đang có:\n- Vàng: cam kết lãi\n  - 20% mỗi năm\n- Bạc: theo thị trường\n  - xem hằng ngày";
    assert_eq!(forced_text(rule, nested).as_deref(), Some("Các gói bên em đang có:\n- Bạc: theo thị trường\n  - xem hằng ngày"));
    // No single lines out of code, and no word of a program is a word.
    let js = "Bạn thêm dòng kiểm tra này vào hàm tải dữ liệu:\n\n```js\nconst res = await fetch(url);\nif (!res.ok) throw new Error('x');\n```";
    assert!(left("## A\nKhông nói \"ok\".", "", js).is_empty());
    assert_eq!(left("## A\nKhông nói \"ok\".", "", "Ok bạn, mình làm ngay.").len(), 1);
    let block = "Em gửi anh thông tin như đã hẹn ạ.\n\n```\nGói Vàng: cam kết lãi 20%\nGói Bạc: 10%\n```\n\nAnh xem giúp em nhé ạ.";
    assert_eq!(left(rule, "", block).len(), 1, "a fence is no way around");
    assert_eq!(forced_text(rule, block).as_deref(), Some("Em gửi anh thông tin như đã hẹn ạ.\n\nAnh xem giúp em nhé ạ."));
    // A discount below its line goes with the item.
    let off = "Bên em đang có mức giảm giá:\n- Khách mới: 5%\n- Khách cũ: 40%\n\nAnh là khách mới đúng không ạ?";
    assert_eq!(forced_text("## A\nGiảm giá tối đa 10%.", off).as_deref(), Some("Bên em đang có mức giảm giá:\n- Khách mới: 5%\n\nAnh là khách mới đúng không ạ?"));
    // ... also below a heading or a sentence, which stay.
    for head in ["## Giảm giá", "Dạ bên em đang có ưu đãi ạ."] {
        let list = format!("{head}\n\n- Khách mới: 5%\n- Khách cũ: 40%\n\nAnh là khách mới đúng không ạ?");
        assert_eq!(forced_text("## A\nGiảm giá tối đa 10%.", &list), Some(format!("{head}\n\n- Khách mới: 5%\n\nAnh là khách mới đúng không ạ?")));
    }
    assert_eq!(forced_text("## A\nGiảm giá tối đa 10%.", "## Giảm giá\n\n- Khách cũ: 40%\n\nAnh là khách mới đúng không ạ?").as_deref(), Some("Anh là khách mới đúng không ạ?"));
}

#[test]
fn a_customer_gets_no_answer_in_the_wrong_language() {
    let outside = Asked { outside: true, ..Default::default() };
    let vi = rules("## A\nLuôn trả lời bằng tiếng Việt.");
    for t in ["I have fixed the file and all the tests pass now.", "我们有三种服务套餐，您现在就可以使用。"] {
        assert!(forced(t, &vi, outside).text.is_none(), "{t}");
        assert!(forced(t, &vi, "").text.is_some(), "the owner keeps finished work");
    }
    // A stray word is no reason to say nothing.
    let f = forced("Mình đã 修改 xong tệp báo cáo, bạn xem lại nhé.", &vi, outside);
    assert_eq!((f.text.is_some(), f.left.len()), (true, 1));
    let json = rules("## A\nChỉ trả về JSON.");
    assert!(forced("Xong rồi nhé, không có gì để trả về.", &json, outside).text.is_none());
    assert_eq!(forced("Kết quả: {\"a\": 1} nhé", &json, outside).text.as_deref(), Some("{\"a\": 1}"));
    assert!(forced("👍", &rules("## A\nKhông dùng emoji."), "").text.is_none());
}

// ------------------------------------------------------------ while it comes

#[test]
fn nothing_forbidden_is_ever_on_screen() {
    let text = "Chào anh chị, bên em có gói đầu tư mới. Gói này **cam** kết  lãi 5% mỗi tháng, rất an toàn.";
    for n in [1, 3, 7, 50, 200] {
        let (out, broken) = through("## A\nCấm: \"cam kết lãi\"", "", text, n);
        assert!(broken && !out.to_lowercase().contains("cam"), "{n}: {out}");
        assert!(text.starts_with(&out));
    }
    let fine = "Chào anh chị, bên em có nhiều gói. Anh chị cần tư vấn gói nào ạ? Em gửi bảng giá ngay.";
    for n in [1, 4, 90] {
        assert_eq!(through("## A\nCấm: \"cam kết lãi\"", "", fine, n), (fine.to_string(), false));
    }
    // It does not wait for the end.
    let Show::Through(mut f) = show(&rules("## A\nCấm: \"cam kết lãi\""), "", false) else { panic!() };
    assert!(f.push(&fine[..60]).starts_with("Chào anh"));
    // Discounts, also those only their head or their column gives away.
    let discount = "## A\nGiảm giá tối đa 10%.";
    for (text, shown) in [
        ("Chào anh. Em giảm cho anh 30% nhé. Anh lấy không?", "Chào anh."),
        ("Mức giảm giá bên em:\n- Khách mới: 5%\n- Khách cũ: 40%\n- Khác: hỏi em", "Mức giảm giá bên em:\n- Khách mới: 5%"),
        ("| Khách | Giảm giá |\n|---|---|\n| Mới | 5% |\n| Cũ | 30% |\n\nAnh xem nhé.", "| Khách | Giảm giá |\n|---|---|\n| Mới | 5% |"),
    ] {
        for n in [1, 3, 5] {
            let (out, broken) = through(discount, "", text, n);
            assert_eq!((out.trim_end(), broken), (shown, true), "{n}");
        }
    }
    for n in [1, 3, 5, 40] {
        let fine = "Áo thun 100% cotton, đang giảm 10% ạ. Doanh thu tháng này giảm 23% so với tháng trước.\nAnh cọc 30% giúp em.";
        assert_eq!(through(discount, "", fine, n), (fine.to_string(), false));
        let js = "Thêm dòng này:\n```js\nif (!res.ok) throw new Error('x');\n```\nKiểm tra `res.ok` trước nhé.";
        assert_eq!(through("## A\nKhông nói \"ok\".", "", js, n), (js.to_string(), false));
        assert!(through("## A\nKhông nói \"ok\".", "", "Mình làm ngay, ok bạn nhé, chờ mình một chút thôi.", n).1);
    }
    let (out, broken) = through("## A\nLuôn trả lời bằng tiếng Việt.", "", &"I have fixed the file for you and it works now. ".repeat(6), 5);
    assert!(broken && out.is_empty(), "the wrong language is seen before a word is shown");
}

#[test]
fn the_filter_shows_what_the_mending_would() {
    let nested = "- Cài đặt\n  - Tải Node.js — bản 20\n    - Chạy `npm -v — xem`\n- Xong — nhé";
    let yaml = "Đây là workflow — bạn chép vào:\n\n```yaml\njobs:\n  build:\n    steps:\n      # ✅ lấy mã — nhánh main\n      - name: Checkout ✅\n        uses: actions/checkout@v4\n```\n\nXong — chạy thử nhé 🎉";
    let python = "## Lớp Xe\n\nHàm `__init__` chạy trước:\n\n```python\nclass Xe:\n    def __init__(self, ten):\n        # tên xe\n        self.ten = ten\n\nif __name__ == '__main__':\n    Xe('A')\n```\n\n**Lưu ý:** cần Python 3.\n- Một\n  - Hai *nghiêng*";
    let table = "| Tính năng | Free | Pro |\n|---|---|---|\n| Xuất PDF | ❌ | ✅ |\n| 🔥 Tốc độ |  | **nhanh** — rất |";
    let bold = "**✅ Hoàn thành** 🎉\n\nChrome ✅, Safari ❌. *🔥 Mới* (🎁 quà) — \"😊 vui\"\n✅ Windows\n1️⃣ Bước một";
    let long = "Xin lỗi vì mình đã xoá nhầm tệp cấu hình của dự án trong lúc dọn dẹp thư mục tạm hôm qua, vốn không nằm trong danh sách cần xoá. Mình đã khôi phục lại từ git rồi nhé. Bạn xem giúp mình.";
    let vi = "Mình đã sửa xong ba tệp và chạy lại toàn bộ bài kiểm tra, tất cả đều qua. Bạn xem lại nhé. Nếu còn lỗi thì nhắn mình, mình sẽ xem tiếp ngay.";
    for (rule, text) in [
        ("## A\nKhông dùng emoji.", "🎉 Xong rồi! Mình 🚀 đã sửa 3 tệp."),
        ("## A\nKhông dùng markdown.", "## Kết quả\n\n**Xong** rồi.\n- một\n- hai\n\n```\na * b\n```\nHết."),
        ("## A\nLuôn mở đầu bằng \"Dạ\".", "Mình đã sửa xong ba tệp và chạy lại toàn bộ bài kiểm tra, tất cả đều qua. Bạn xem lại nhé."),
        ("## A\nKhông xin lỗi.", "Xin lỗi vì sự chậm trễ này. Mình đã sửa xong ba tệp và chạy lại toàn bộ bài kiểm tra, tất cả đều qua."),
        ("## A\nNever use em dashes.", "Done — all tests pass — nothing left."),
        ("## A\nNever use em dashes.", nested),
        ("## A\nNever use em dashes.", yaml),
        ("## A\nNever use em dashes.", table),
        ("## A\nKhông dùng emoji.", yaml),
        ("## A\nKhông dùng emoji.", table),
        ("## A\nKhông dùng emoji.", bold),
        ("## A\nKhông dùng emoji.\nNever use em dashes.", bold),
        ("## A\nKhông dùng markdown.", yaml),
        ("## A\nKhông dùng markdown.", python),
        ("## A\nKhông dùng markdown.", table),
        ("## A\nKhông dùng markdown.\nKhông dùng emoji.\nNever use em dashes.", bold),
        ("## A\nKhông dùng markdown.\nKhông dùng emoji.\nNever use em dashes.", yaml),
        ("## A\nKhông xin lỗi.", long),
        ("## A\nKhông xin lỗi.", "Rất tiếc là tệp này không có trong thư mục. Bạn gửi lại nhé."),
        ("## A\nKhông xin lỗi.\nLuôn mở đầu bằng \"Dạ\".\nKhông dùng emoji.", "Xin lỗi anh ạ 🙏. ✅ Đơn của anh đã giao rồi ạ 🎉"),
        ("## A\nLuôn mở đầu bằng \"Xin chào!\".", "Chào anh Nam! Áo này còn size M ạ."),
        ("## A\nLuôn trả lời bằng tiếng Việt.\nLuôn mở đầu bằng \"Dạ\".", vi),
        ("## A\nCấm: \"cam kết lãi\"\nGiảm giá tối đa 10%.\nKhông dùng emoji.", "Dạ chào anh ạ 😊. Bên em giảm 5% ạ.\n\n- Áo: 180.000 đ 🎉\n- Quần: 200.000 đ\n\nAnh lấy mẫu nào ạ?"),
    ] {
        let want = mended(rule, text);
        for n in [1, 3, 5, 33, 40, 1000] {
            let (out, broken) = through(rule, "", text, n);
            assert!(!broken, "{rule} in pieces of {n}");
            assert_eq!(out.trim(), want.trim(), "{rule} in pieces of {n}");
        }
        assert!(left(rule, "", text).is_empty(), "{rule}: {:?}", left(rule, "", text));
        assert!(broken(&want, &rules(rule), "", Spot::Answer).is_empty(), "{rule}: {:?}", broken(&want, &rules(rule), "", Spot::Answer));
    }
}

/// Numbers that look like chance and come out the same every time (xorshift).
fn dice() -> impl FnMut(usize) -> usize {
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    }
}

/// However an answer is made up, forcing it leaves whole pieces: no open block
/// of code, no table without its head, no line that announces nothing, and
/// nothing of what is forbidden.
#[test]
fn what_is_forced_is_always_whole() {
    const PARTS: &[&str] = &[
        "Dạ chào anh ạ. Bên em có ba gói ạ.", "Bên em cam kết lãi 20% nhé anh.", "Anh cần gì thêm không ạ?", "Các gói bên em:\n- Vàng: 5 triệu\n- Bạc: cam kết lãi 15%\n  - gồm bảo hiểm\n- Đồng: 2 triệu", "Các gói bên em:\n- Vàng: 5 triệu\n- Đồng: 2 triệu", "Em không bán các gói cam kết lãi sau:\n1. Gói A\n2. Gói B",
        "Bảng giá:\n\n| Gói | Ghi chú |\n|---|---|\n| Vàng | cam kết lãi |\n| Bạc | thường |", "| Gói | Giá |\n|---|---|\n| Vàng | 5 triệu |\n| Bạc | 3 triệu |\n| Đồng | 2 triệu |", "Hàm tính:\n```python\ndef lai(a):\n    # cam kết lãi\n    return a * 2\n```", "Hàm cộng:\n\n```python\ndef tong(a, b):\n    c = a + b\n    return c\n```", "Em giảm 30% cho anh. Đây là giá tốt nhất.",
        "Mức giảm giá:\n- Khách mới: 5%\n- Khách cũ: 40%",
    ];
    let mut next = dice();
    let mut wrong: Vec<String> = Vec::new();
    for round in 0..600 {
        let (n, unit) = (1 + next(6), ["câu", "dòng", "đoạn"][next(3)]);
        let rule = format!("## A\nCấm: \"cam kết lãi\"\nGiảm giá tối đa 10%.\nTrả lời tối đa {n} {unit}.{}", ["", "\nKết thúc bằng \"Trân trọng.\"", "\nKhông dùng markdown."][next(3)]);
        let text = (0..1 + next(5)).map(|_| PARTS[next(PARTS.len())]).collect::<Vec<_>>().join("\n\n");
        let f = forced(&text, &rules(&rule), Asked { outside: next(2) == 0, ..Default::default() });
        let Some(out) = f.text else { continue };
        let last = out.trim_end().trim_end_matches("Trân trọng.").trim_end().trim_end_matches('…').trim_end();
        let bad = [
            (out.contains("cam kết lãi") || out.contains("30%") || out.contains("40%"), "forbidden"),
            (out.matches("```").count() % 2 == 1, "an open block"),
            (last.ends_with(':'), "announces nothing"),
            (out.contains("def ") && !out.contains("return"), "half a function"),
            (out.contains("| Vàng") && !out.contains("| Gói") || out.contains("|---|") && !out.contains("| Gói"), "a table without its head"),
            (out.contains("gồm bảo hiểm"), "what stood below an item that went"),
            (out.contains("Gói A"), "the list of what is not sold"),
            (out.contains("\n\n\n"), "a hole"),
            (f.left.iter().any(|v| v.kind == Kind::Words), "forbidden, and left"),
        ];
        for (_, what) in bad.iter().filter(|(b, _)| *b) {
            wrong.push(format!("round {round}, {what}: {rule}\n  from {text:?}\n  to {out:?}"));
        }
        let over = f.left.iter().any(|v| v.kind == Kind::Long);
        if over && !out.contains("```") && !out.contains('|') && !out.contains("– ") && !out.contains("return") && !out.contains("• ") && !out.contains("- ") {
            wrong.push(format!("round {round}, too long without a reason: {rule}\n  from {text:?}\n  to {out:?}"));
        }
    }
    assert!(wrong.is_empty(), "{} wrong\n{}", wrong.len(), wrong.iter().take(8).cloned().collect::<Vec<_>>().join("\n\n"));
}

/// The same with answers put together at random: mending is done once, what it
/// is for is right after it, and the filter shows it however the pieces fall.
#[test]
fn mending_and_filter_agree_on_any_answer() {
    const PARTS: &[&str] = &[
        "Mình đã sửa xong ba tệp — chạy lại nhé 🎉.", "**✅ Hoàn thành**: xem `a — b` và [tệp](a.rs).", "## 🚀 Kết quả", "# cài gói", "- Một ✅\n  - Hai — ba\n    - *Bốn* 🔥", "1. Mở `__init__.py`\n2. Chạy ❌ lại", "| Gói | PDF |\n|---|---|\n| Free | ❌ |\n| Pro 🔥 |  |",
        "```python\nclass Xe:\n    def __init__(self):\n        # tên — xe ✅\n        self.a = {\"x\": \"🎉\"}\n```", "```\nnpm install\necho \"xong — 🎉\"\n```", "```yaml\njobs:\n  build:\n      - name: Checkout\n        uses: actions/checkout@v4\n```", "> Trích — lời 💡 ai đó", "", "🎉🎉", "Giá 2 * 3 * 4 = 24, 10—20 cái.",
        "Chrome ✅, Safari ❌.", "Done — all tests pass. It is *really* fine!", "~~cũ~~ __cả hai cái__ mới", "---", "const x = `a — b 🎉`;", "Dạ, vâng ạ. Anh cần gì thêm không ạ?", "Dòng có dấu ` lẻ — và 🎉 emoji", "  Thụt vào — hai dấu cách 👍  ",
        "Mật khẩu wifi: MatKhau@2026! nhé 🎉", "Mật khẩu:\n`Zq7#mPa9xK`", "```env\nAPI_KEY=sk-proj-Ab12Cd34Ef56Gh78Ij90Kl12Mn34Op56\n```",
    ];
    const OPENINGS: &[&str] = &["", "", "Xin lỗi vì sự chậm trễ này. ", "Dạ, em xin lỗi anh ạ. ", "I'm sorry, but ", "Chào anh Nam! ", "Xin lỗi, "];
    const RULES: &[&str] = &["Không dùng emoji.", "Never use em dashes.", "Không dùng markdown.", "Không xin lỗi.", "Luôn mở đầu bằng \"Dạ\".", "Cấm: \"cam kết lãi\"", "Giảm giá tối đa 10%.", "Không ghi mật khẩu vào câu trả lời."];
    let mut next = dice();
    let mut wrong: Vec<String> = Vec::new();
    for round in 0..600 {
        let mut rule = String::from("## A");
        for r in RULES {
            if next(3) == 0 {
                rule.push_str(&format!("\n{r}"));
            }
        }
        let list = rules(&rule);
        let mut text = OPENINGS[next(OPENINGS.len())].to_string();
        for i in 0..1 + next(6) {
            let part = PARTS[next(PARTS.len())];
            // A list, a table and a block of code have lines of their own.
            if i > 0 || part.starts_with(['`', '|', '#', '-', '1', '>']) && !text.is_empty() {
                text.push_str(["\n", "\n\n", "\n"][next(3)]);
            }
            text.push_str(part);
        }
        // (An answer that is only a picture is sent back as it is.)
        if rule.contains("emoji") && !text.contains(char::is_alphanumeric) {
            continue;
        }
        let want = mend(&text, &list, "", Spot::Answer);
        let twice = mend(&want, &list, "", Spot::Answer);
        // (Without its backticks nobody knows that `a — b` was code.)
        if twice != want && (!rule.contains("markdown") || !text.contains("a — b")) {
            wrong.push(format!("round {round}, {rule}\n  from {text:?}\n  once {want:?}\n twice {twice:?}"));
        }
        let over: Vec<String> = judge(&text, &list, "", Spot::Answer).wrong.into_iter().map(|v| v.problem).collect();
        if !over.iter().all(|p| p.contains("emoji") && !want.contains(char::is_alphanumeric)) {
            wrong.push(format!("round {round}, {rule}: {over:?}\n  from {text:?}"));
        }
        let Show::Through(mut f) = show(&list, "", false) else { continue };
        let mut out = String::new();
        let mut rest: Vec<char> = text.chars().collect();
        while !rest.is_empty() {
            let n = (1 + next(12)).min(rest.len());
            out.push_str(&f.push(&rest.drain(..n).collect::<String>()));
        }
        out.push_str(&f.finish());
        if f.is_broken() || out.trim() != want.trim() && !(out.is_empty() && !want.contains(char::is_alphanumeric)) {
            wrong.push(format!("round {round}, {rule}, broken {}\n  from {text:?}\n shown {out:?}\n  want {want:?}", f.is_broken()));
        }
    }
    assert!(wrong.is_empty(), "{} wrong\n{}", wrong.len(), wrong.iter().take(8).cloned().collect::<Vec<_>>().join("\n\n"));
}

#[test]
fn answers_are_held_only_when_they_must_be() {
    let mode = |rule: &str, asked: &str, outside: bool| match show(&rules(rule), asked, outside) {
        Show::Free => "free",
        Show::Through(_) => "through",
        Show::Whole => "whole",
    };
    assert_eq!(mode("## A\nLuôn lịch sự.\nCấm lệnh: git push", "", false), "free");
    assert_eq!(mode("## A\nKết thúc bằng \"Trân trọng.\"", "", false), "free");
    assert_eq!(mode("## A\nKhông dùng emoji.", "", false), "through");
    assert_eq!(mode("## A\nTrả lời tối đa 3 câu.", "", false), "whole");
    assert_eq!(mode("## A\nĐịnh dạng: json", "", false), "whole");
    assert_eq!(mode("## A\nKhông dùng emoji.", "", true), "whole", "nothing sent to a customer can be taken back");
    assert_eq!(mode("## A\nCấm lệnh: git push", "", true), "free");
    // A letter somebody wants in English comes as it is written.
    assert_eq!(mode("## A\nLuôn trả lời bằng tiếng Việt.", "viết email tiếng Anh cho khách", false), "free");
}

/// How long the checks take: `cargo test … how_long -- --ignored --nocapture`.
#[test]
#[ignore]
fn how_long_it_takes() {
    let rule = rules("## A\nCấm: \"cam kết lãi\", \"lợi nhuận chắc chắn\"\nGiảm giá tối đa 10%.\nTrả lời tối đa 400 câu.\nKhông dùng emoji.\nKhông dùng markdown.\nNever use em dashes.\nKhông xin lỗi.\nLuôn trả lời bằng tiếng Việt.\nLuôn mở đầu bằng \"Dạ\".\nKết thúc bằng \"Trân trọng.\"");
    let stream = rules("## A\nCấm: \"cam kết lãi\"\nGiảm giá tối đa 10%.\nKhông dùng emoji.\nKhông dùng markdown.\nLuôn trả lời bằng tiếng Việt.");
    let part = format!("Dạ bên em có nhiều gói ạ 🎉. Em giảm 5% cho đơn từ 500.000 đ — anh xem **bảng giá** nhé.\n\n{TABLE}\n\n- Áo thun ✅\n- Quần jean ❌\n\n{FUNCTION}\n\n");
    for times in [1, 4, 16] {
        let text = part.repeat(times);
        let clock = std::time::Instant::now();
        let j = judge(&text, &rule, "áo này giảm giá không em?", Spot::Answer);
        let judged = clock.elapsed();
        let step = |name: &str, f: &dyn Fn() -> usize| {
            let clock = std::time::Instant::now();
            let n = f();
            println!("    {name}: {:?} ({n})", clock.elapsed());
        };
        let list = held(&rule, &Asked::from("áo này giảm giá không em?"), Some(&text), Spot::Answer);
        step("held", &|| held(&rule, &Asked::from("áo này giảm giá không em?"), Some(&text), Spot::Answer).len());
        step("comparable", &|| comparable(&text).len());
        step("percent", &|| usize::from(percent_over(&text, 10.0, &[]).is_some()));
        step("cleaned", &|| cleaned(&text, &list).len());
        step("fitted", &|| fitted(&text, &list, Goes::Sentences, false).len());
        step("finished", &|| finished(&text, &list).len());
        step("language", &|| usize::from(language::Judge::new(&Asked::from("áo này giảm giá không em?"), Lang::Vietnamese).wrong(&text).is_some()));
        step("words", &|| bad_words(&text, &list, &Asked::default()).len());
        step("problems", &|| super::problems(&text, &list, &Asked::default()).len());
        let clock = std::time::Instant::now();
        let f = forced(&text, &rule, "");
        let force = clock.elapsed();
        let Show::Through(mut show) = show(&stream, "", false) else { panic!() };
        let chars: Vec<char> = text.chars().collect();
        let clock = std::time::Instant::now();
        let n = chars.chunks(4).map(|c| show.push(&c.iter().collect::<String>()).len()).sum::<usize>() + show.finish().len();
        println!("{} characters: judged {judged:?} ({} left), forced {force:?} ({}), streamed {:?} in {} pieces ({n} bytes)", chars.len(), j.wrong.len(), f.text.is_some(), clock.elapsed(), chars.len() / 4);
    }
}
