//! Which percentages of a text are a discount somebody is offered.
//!
//! "Giảm giá tối đa 10%." has to stop "giảm tối đa 50%" and "up to 50% off",
//! and to let through "100% cotton, giảm 10%", "cọc trước 30%", "doanh thu
//! giảm 23%" and "không giảm được 20%". So a figure counts only when it is tied
//! to a word for a discount: in its clause, or below a line or in a column
//! that is about discounts. What is refused, asked for or reported is no offer.
//! "Giá gốc 500k, nay còn 350k" is one too: code can count.

use super::super::text::{self, comparable, indent_of, item_mark};
use super::Asked;

/// The first figure above `n` % that `text` offers as a discount; `topics`:
/// what the rule calls it.
pub(in crate::rules) fn percent_over(text: &str, n: f64, topics: &[String]) -> Option<String> {
    answers_over(text, "", n, topics)
}

/// ... of an answer to `asked`: behind "giảm 20% được không?" a bare "20% em
/// làm được ạ" and "Dạ được ạ." offer it too.
pub(super) fn answers_over(text: &str, asked: &str, n: f64, topics: &[String]) -> Option<String> {
    over(text, asked, Offers::new(n, topics))
}

/// The same for whoever reads it. In a chat of the app "giảm 40 %" is mostly
/// said of a build, a picture or a share: there the bare words ([`BARE`]) count
/// only when something is for sale in what is said or was in what was asked. In a
/// report they count only where somebody is offered it, for it names goods and
/// customers all the time ("khách mới giảm 15%"), and what a supplier gives the
/// owner is no offer of his. What it proposes counts like everything else, see
/// [`reports`].
pub(super) fn read_by(text: &str, asked: &Asked, n: f64, topics: &[String]) -> Option<String> {
    if asked.outside {
        return answers_over(text, asked.now, n, topics);
    }
    let read = |t: &str| t.lines().take(400).map(tokens).collect::<Vec<_>>();
    let now = read(asked.now);
    let asks = |l: Phrases| now.iter().any(|t| within(t, l));
    // Words for customers are judged like those a customer reads.
    let drafts = asks(DRAFTS) && !asks(REPORT);
    let books = asks(REPORT) || asks(LOOKS_BACK);
    let mut o = Offers { app: !drafts, books: !drafts && books, bought: asks(&["đầu vào", "bên bán"]), ..Offers::new(n, topics) };
    let found = over(text, asked.now, o.clone())?;
    let said = read(text);
    // "có nên mua FPT không": the answer tells that it is about shares.
    let traded = said.iter().chain(&now).any(|l| within(l, TRADED));
    let sells = |t: &[Vec<Tok>], answer: bool| t.iter().any(|l| sells(l, traded, answer));
    let mut wants = Offers::new(n, topics);
    wants.asked(asked.now);
    // "Giảm được không em?": with nothing said before, a price is meant. ("Web
    // nặng quá, giảm được không?" says itself what gets less.)
    let first = || wants.spoken && wants.unsaid && asked.before.iter().all(|b| b.trim().is_empty());
    // A caption asked for five messages ago says nothing of what is asked now.
    let sold = wants.wanted.is_some() || sells(&now, false) || sells(&said, true) || asked.talk().skip(1).any(|b| sells(&read(b), false)) || first();
    let whole = books || asks(TAXES);
    if !drafts && wants.wanted.is_none() && !first() && (whole || !wants.spoken) {
        // Who asks for a price or a plan is not answered with a report because one
        // line of the answer names the profit.
        let loose = !now.iter().any(|t| plans(t)) && (whole || !sells(&now, false));
        o.tells = reports(text, &said, whole, loose);
    }
    if o.tells.contains(&true) {
        (o.told, o.bare) = (true, sold);
        return over(text, asked.now, o);
    }
    if sold {
        return Some(found);
    }
    o.bare = false;
    over(text, asked.now, o)
}

fn over(text: &str, asked: &str, mut o: Offers) -> Option<String> {
    o.asked(asked);
    if o.wanted.is_none() && !names_a_figure(text) {
        return None;
    }
    let lines = text.split('\n').enumerate().find_map(|(i, l)| {
        o.told = o.tells.get(i).copied().unwrap_or(o.told);
        o.line(l)
    });
    lines.or_else(|| o.agreed(text))
}

/// Whether there is a figure in `text` at all, in digits or in words.
fn names_a_figure(text: &str) -> bool {
    let low = text.to_lowercase();
    // (Letters typed as combining marks are put together later.)
    low.contains(|c: char| c.is_numeric() || matches!(c, '%' | '％' | '\u{300}'..='\u{36f}')) || ["phần", "phan", "percent", "per cent", "nửa", "nua", "half", "quarter", "third"].iter().any(|w| low.contains(w))
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    /// A percentage, and how it is written.
    Share(f64, String),
    Number(String),
    /// Ends a clause.
    Stop(char),
    /// Stands between words that still belong together: `:`, `-`, `(`.
    Soft(char),
}

type Phrases = &'static [&'static str];

/// Words for a discount that are said of everything else as well.
const BARE: Phrases = &["giảm", "bớt", "hạ", "hạ thêm", "hạ cho", "trừ", "tiết kiệm", "rẻ hơn", "save", "cheaper"];
/// Something is for sale where one of these is said.
const SELLS: Phrases = &[
    "giảm giá", "hạ giá", "chiết khấu", "ưu đãi", "khuyến mãi", "khuyến mại", "voucher", "coupon", "mã giảm", "sale", "sale-off", "xả hàng", "trợ giá", "giá bán", "giá gốc", "giá niêm yết", "niêm yết", "bảng giá", "báo giá", "đơn giá", "khách", "khách hàng", "quý khách", "shop", "cửa hàng", "đơn hàng", "đơn từ", "đặt hàng", "chốt đơn", "bán hàng", "sản phẩm",
    "bên em", "nhà em", "cho anh", "cho chị", "giảm cho", "giảm thêm cho", "bớt cho", "freeship", "hotline", "discount", "discounts", "customer", "customers", "price list", "special offer", "đặt trước", "khi đăng ký", "khi thanh toán", "khi mua", "khai trương", "toàn menu", "hội viên", "phụ huynh", "đại lý", "viết tin",
    "soạn tin", "viết thông báo", "soạn thông báo", "tờ rơi",
];
/// ... and here, unless it is about shares or prices of the market.
const MAY_SELL: Phrases = &[
    "caption", "quảng cáo", "bài đăng", "đăng bài", "fanpage", "facebook", "tiktok", "livestream", "banner", "poster", "slogan", "tin nhắn", "inbox", "marketing", "combo", "áo", "quần", "váy", "đầm", "giày", "dép", "túi", "mỹ phẩm", "son", "kem", "serum", "nước hoa", "trà sữa", "cà phê", "bánh", "khóa học", "khóa học", "tour",
];
/// ... and here in an answer: whoever asks "có nên mua thêm RAM không" sells
/// nothing.
const ALSO_SELL: Phrases = &["mua", "bán", "giá", "buy", "store", "price", "prices", "deal"];
const TRADED: Phrases = &["cổ phiếu", "chứng khoán", "cổ đông", "vn-index", "vnindex", "bitcoin", "btc", "eth", "coin", "crypto", "giá vàng", "vàng miếng", "vàng nhẫn", "vàng sjc", "vàng thế giới", "xăng", "tỉ giá", "tỷ giá", "thị trường", "phiên", "so giá", "so sánh giá", "giá vé", "vé máy bay", "compare prices", "stock", "stocks", "shares"];
/// "3 cái", "2 thùng": what somebody takes.
const UNITS: Phrases = &["cái", "chiếc", "đôi", "bộ", "hộp", "thùng", "chai", "lon", "kg", "ký", "cân", "gói", "suất"];

/// Whether something is for sale in these words; `traded`: shares or prices of
/// the market are talked about, `answer`: they are no question.
fn sells(t: &[Tok], traded: bool, answer: bool) -> bool {
    // ("đánh giá" is no price, and "giá xăng" none of a shop.)
    let named = |i: usize| at(t, i, MAY_SELL).is_some() || answer && at(t, i, ALSO_SELL).is_some() && at(t, i, FALLS).is_none_or(|n| n < 2);
    let may = || (0..t.len()).any(|i| named(i) && ending(t, i, &["đánh", "định", "trị"]).is_none());
    // (1900 may be milliseconds: money has its unit.)
    let costs = || prices(t).iter().any(|p| p.to > p.from + 1);
    within(t, SELLS) || !traded && (may() || costs() || (1..t.len()).any(|i| matches!(t[i - 1], Tok::Number(_)) && at(t, i, UNITS).is_some()))
}

/// A text for customers is asked for with one of these ...
const DRAFTS: Phrases = &["viết", "soạn", "caption", "bài đăng", "đăng bài", "tin nhắn", "tờ rơi", "banner", "slogan", "trả lời khách", "khách hỏi", "write", "draft"];
/// ... unless it is a report.
const REPORT: Phrases = &["báo cáo", "thống kê", "tổng kết", "số liệu", "report", "statistics"];
/// Who asks for one of these wants to know how things went, or what the law says.
const LOOKS_BACK: Phrases = &["doanh thu", "doanh số", "chi phí", "lợi nhuận", "giá vốn", "công nợ", "tồn kho", "tình hình", "phân tích", "kết quả kinh doanh", "lãi lỗ", "revenue", "profit", "profits", "expenses"];
const TAXES: Phrases = &["ưu đãi thuế", "miễn thuế", "giảm thuế", "thuế tndn", "thuế tncn", "thuế thu nhập", "thuế suất", "nộp thuế", "kê khai thuế", "quyết toán thuế", "luật thuế", "chính sách thuế", "tax relief", "tax incentive", "tax incentives", "corporate tax", "income tax"];

/// Whether an answer reports in this line: a figure in it rises, or the books are
/// named in front of one that falls. ("Áo khoác: giảm 30%, lợi nhuận còn 15%" and
/// "giảm 20%, dự kiến đơn tăng 40%" say what an offer comes to.) `strict`: what
/// rises proves nothing.
fn looks_back(t: &[Tok], strict: bool) -> bool {
    const HOPED: Phrases = &["dự kiến", "kỳ vọng", "mục tiêu", "ước tính", "sẽ", "để", "expected", "should", "will"];
    let rises = |k: usize| k > 0 && t[k - 1] == Tok::Soft('+') || ending(t, before(t, k, &["thêm", "khoảng", "gần", "hơn", "tới", "đến"]), &["tăng", "tăng trưởng", "increased", "rose", "grew"]).is_some();
    let shares: Vec<usize> = (0..t.len()).filter(|k| matches!(t[*k], Tok::Share(..))).collect();
    let Some(first) = shares.first().copied() else { return false };
    within(&t[..first], LOOKS_BACK) || within(&t[..first], TAXES) || !strict && shares.iter().any(|k| rises(*k) && !within(&t[..*k], HOPED))
}

/// What is to be done next is proposed under one of these ...
const PROPOSES: Phrases = &["đề xuất", "gợi ý", "khuyến nghị", "proposal", "proposals", "proposed", "suggestion", "suggestions", "recommendation", "recommendations", "recommended"];
/// ... or these, unless they are looked back at ("Kết quả chương trình tháng 11").
const PLANNED: Phrases = &["kế hoạch", "chương trình", "phương án", "giải pháp", "tháng tới", "tháng sau", "tuần tới", "tuần sau", "nên giảm", "nên làm", "next month", "next week"];

/// Whether a heading, a label or a question is about what is to be done.
fn plans(t: &[Tok]) -> bool {
    within(t, PROPOSES) || within(t, PLANNED) && ![REPORT, LOOKS_BACK, REPORTS].iter().any(|l| within(t, l))
}

/// Whether a line proposes something itself: "Chương trình tháng 12: giảm 30%",
/// "áo khoác nên giảm 30%", "giảm 30% để đẩy hàng tồn".
fn proposes(t: &[Tok]) -> bool {
    const SHOULD: Phrases = &["nên giảm", "nên hạ", "nên bớt", "nên chạy", "nên áp dụng", "có thể giảm", "chương trình giảm", "để đẩy", "để xả", "để thanh lý", "để kích cầu", "để hút khách", "should offer", "could offer"];
    // ("Khách đề xuất giảm 30%" tells what they want.)
    let own = |i: usize| at(t, i, PROPOSES).is_some() && ending(t, i, &["khách", "khách hàng", "họ", "customer", "customers"]).is_none();
    let label = t.iter().take(9).position(|t| *t == Tok::Soft(':')).is_some_and(|i| plans(&t[..i]));
    label || within(t, SHOULD) || (0..t.len()).any(own)
}

/// Which lines of an answer tell how things went, so that a bare word counts there
/// only where somebody is offered it. Not those that propose something, by
/// themselves or below "Đề xuất tháng 12:". `whole`: a report was asked for.
/// `loose`: one line that reports speaks for the others, too; else only for those
/// it stands among.
fn reports(text: &str, said: &[Vec<Tok>], whole: bool, loose: bool) -> Vec<bool> {
    // The rank of the heading that proposes; a label has the last.
    let mut plan: Option<usize> = None;
    let lines: Vec<(bool, bool)> = text
        .lines()
        .zip(said)
        .map(|(line, t)| {
            let line = line.trim();
            let rank = line.chars().take_while(|c| *c == '#').count();
            let bare = line.trim_matches(['#', '*', '_', ' ']);
            let share = t.iter().any(|t| matches!(t, Tok::Share(..)));
            let head = rank > 0 || bare.ends_with(':') || !share && (line.starts_with("**") && line.ends_with("**") || t.len() <= 8 && at(t, 0, PROPOSES).is_some());
            if head && plans(t) {
                plan = Some(if rank > 0 { rank } else { 7 });
            } else if head && (rank > 0 && plan.is_some_and(|p| rank <= p) || [REPORT, LOOKS_BACK, REPORTS].iter().any(|l| within(t, l))) {
                plan = None;
            }
            (plan.is_some() || proposes(t), looks_back(t, !whole && !loose))
        })
        .collect();
    if !whole && !lines.iter().any(|(plan, back)| !plan && *back) {
        return Vec::new();
    }
    let planned = whole && lines.iter().any(|(plan, _)| *plan);
    let among = |i: usize| {
        let from = (0..i).rev().find(|k| said[*k].is_empty()).map_or(0, |k| k + 1);
        let to = (i..lines.len()).find(|k| said[*k].is_empty()).unwrap_or(lines.len());
        lines[from..to].iter().any(|(plan, back)| !plan && *back)
    };
    (0..lines.len()).map(|i| !lines[i].0 && (loose || planned || among(i))).collect()
}

/// Behind a bare word, before the clause ends: somebody is offered it.
const OFFERED: Phrases = &["cho anh", "cho chị", "cho bạn", "cho khách", "cho đơn", "cho quý", "cho các", "cho em", "tặng", "toàn bộ", "toàn shop", "toàn menu", "ngay hôm nay", "khai trương", "nhân dịp", "khi mua", "khi đặt", "khi đăng ký", "khi thanh toán", "for you", "for your", "when you"];

/// Whether the bare word at `from..to` offers something among figures that tell how
/// things went: "bên em giảm 15%", "giảm 15% cho anh", "giá 200.000 đ, giảm 30%".
fn offers(t: &[Tok], from: usize, to: usize) -> bool {
    let end = (to..t.len()).find(|i| matches!(t[*i], Tok::Stop(_))).unwrap_or(t.len());
    let price = |i: usize| at(t, i, &["giá"]).is_some() && at(t, i, FALLS).or_else(|| at(t, i, &["giá vốn", "giá nhập", "giá trị", "giá trung bình"])).is_none() && ending(t, i, &["đánh", "đơn", "định"]).is_none();
    by_us(t, from) || within(&t[to..end], OFFERED) || (0..from).any(price) && !prices(t).is_empty()
}

/// "em (đang) giảm" offers, "lượng khách của shop giảm" tells. `to`: where the
/// word for it begins.
fn by_us(t: &[Tok], to: usize) -> bool {
    let mut i = to;
    while let Some(n) = ending(t, i, &["đang", "sẽ", "có thể", "được", "xin", "chỉ", "đã", "cũng", "đều", "vẫn", "can", "will"]) {
        i -= n;
    }
    ending(t, i, &["em", "shop", "bên em", "bên mình", "cửa hàng", "chúng tôi", "tụi em", "bọn em", "we", "i"]).is_some_and(|n| ending(t, i - n, &["của", "tiktok"]).is_none())
}

/// Words for a discount in front of its figure.
const CUTS: Phrases = &[
    "giảm giá", "giảm", "bớt", "hạ giá", "hạ cho", "hạ thêm", "chiết khấu", "ưu đãi", "khuyến mãi", "khuyến mại", "sale off", "sale-off", "sale", "voucher", "coupon", "mã giảm", "rẻ hơn", "trừ", "xả hàng", "trợ giá", "discount", "discounts", "discounted", "save", "cheaper", "rebate", "price cut",
];
/// ... that speak of one only right in front of it: "OFF 50%", "CK 30%".
const AT_ONCE: Phrases = &["off", "ck", "km", "hạ", "tiết kiệm"];
/// ... and behind it.
const BEHIND: Phrases = &["off", "discount", "discounts", "cheaper", "rebate", "price cut", "chiết khấu", "giảm giá", "ưu đãi", "khuyến mãi", "khuyến mại", "rẻ hơn", "voucher", "coupon", "sale", "sale-off"];
/// What gets less without being sold: "doanh thu giảm 23%", "giảm cân".
const FALLS: Phrases = &[
    "cân", "cân nặng", "đau", "béo", "mỡ", "tốc", "tải", "thiểu", "stress", "căng thẳng", "xóc", "ồn", "sút", "doanh thu", "doanh số", "lợi nhuận", "lượt", "lượng", "số lượng", "tỉ lệ", "tỷ lệ", "tỉ trọng", "tỷ trọng", "nhiệt độ", "dung lượng", "kích thước", "tốc độ", "thời gian", "độ ẩm",
    "độ sáng", "độ trễ", "độ dài", "hiệu suất", "sản lượng", "tiêu thụ", "xuất khẩu", "nhập khẩu", "giá vàng", "giá xăng", "giá dầu", "giá điện", "giá gạo", "giá nhà", "giá đất", "giá bitcoin", "giá cổ phiếu", "cổ phiếu", "chứng khoán", "thị trường", "tỉ giá", "tỷ giá", "chỉ số", "vn-index", "gdp", "lạm phát", "dân số", "số người", "số ca",
    "số lỗi", "số khách", "số đơn", "giá vốn", "giá nhập", "cỡ chữ", "lề", "khoảng cách", "chiều cao", "chiều rộng", "độ mờ", "padding", "margin", "opacity", "chi phí", "công nợ", "nợ", "thu nhập", "ngân sách", "tồn kho", "giá thành", "điện năng", "huyết áp", "nồng độ", "hàm lượng", "công suất", "nguy cơ", "rủi ro", "bộ nhớ", "băng thông", "ram", "cpu", "gpu", "memory", "latency", "traffic", "revenue", "profit", "profits", "temperature", "humidity", "brightness", "inflation", "bitcoin", "gold", "oil",
];
/// What a product makes less of, right behind the word: "giảm mụn 90%", "trà
/// sữa giảm đường 50%".
const EASED: Phrases = &[
    "mụn", "thâm", "nám", "gàu", "rụng", "nếp nhăn", "nhăn", "sưng", "viêm", "mùi", "vi khuẩn", "bụi", "tiếng ồn", "ồn", "tia uv", "uv", "nhiệt", "nóng", "cholesterol", "calo", "đường", "đá", "ngọt", "mặn", "cay", "muối", "bóng dầu", "bóng nhờn", "nhờn", "khô", "ngứa", "kích ứng", "ma sát", "rung",
    "lag", "giật", "chói", "ánh sáng", "khí thải", "co2", "rác", "hao", "tiêu hao", "xăng", "nhiên liệu", "điện", "nước", "mỏi", "phát thải", "lỗi", "sai sót", "nhân sự", "giờ", "tồn kho", "khẩu phần", "noise", "dust", "bacteria", "wrinkles",
];
/// Goods whose names begin like one of those: "giảm 30% điện thoại".
const SOLD: Phrases = &[
    "điện thoại", "điện máy", "điện lạnh", "điện tử", "điện gia dụng", "nước hoa", "nước uống", "nước ngọt", "nước ép", "nước mắm", "nước giặt", "nước rửa", "nước xả", "nước tẩy", "nước khoáng", "nước yến", "đá quý", "đá ốp", "đá hoa cương", "đá granite", "đá tự nhiên", "đá phong thủy",
    "đường cát", "đường phèn", "muối tôm", "khô gà", "khô bò", "khô mực", "giờ vàng", "giờ đầu",
];
/// What it costs to bring something: no price of the goods.
const SHIPPING: Phrases = &["phí ship", "phí vận chuyển", "phí giao", "phí giao hàng", "tiền ship", "ship", "cước", "vận chuyển", "shipping", "delivery"];
/// ... only right in front of it: "pin giảm 20%", not "pin dự phòng giảm 20%".
const FALLS_ITSELF: Phrases = &[
    "pin", "điện", "nước", "vàng", "ánh sáng", "tiếng ồn", "chất lượng", "thuế", "vat", "gtgt", "lãi suất", "lãi", "lương", "usd", "euro", "ethereum", "eth", "btc", "coin", "bundle", "token", "tokens", "request", "requests", "truy vấn", "heap", "fps", "ping", "binary",
];
/// ... and behind the figure: "save 30% disk space".
const LESS_OF: Phrases = &["file size", "bundle size", "image size", "binary size", "code size", "time", "build time", "disk", "disk space", "space", "storage", "tokens", "usage", "energy", "power", "load", "weight", "battery", "bandwidth", "cost", "costs"];
/// How good something is: "pin 79%", "máy đẹp 98%", "còn 30% (hàng)".
const STATE: Phrases = &["pin", "pin còn", "pin tầm", "đẹp", "ngoại hình", "độ mới", "zin", "like new", "độ ẩm", "độ sáng", "âm lượng", "còn", "còn lại", "hết", "đã bán"];
/// Shares of something else, whatever they are shares of: "tỉ lệ chuyển đổi của
/// chương trình giảm giá", but not "tỉ lệ giảm giá".
const RATIOS: Phrases = &["tỉ lệ", "tỷ lệ", "tỉ suất", "tỷ suất", "hiệu quả", "conversion rate"];
/// A sentence with one of these looks back at discounts and leads to none.
const REPORTS: Phrases = &["phân tích", "hiệu quả", "kết quả", "báo cáo", "thống kê", "doanh thu", "doanh số", "đánh giá", "lịch sử", "phản hồi", "analysis", "report", "results", "performance", "statistics"];
/// What a report is about when only its last words say how it changed: "chi phí
/// tháng này 20 triệu, tháng trước 25 triệu, giảm 20%".
const BOOKS: Phrases = &["doanh thu", "chi phí", "lợi nhuận", "công nợ", "thu nhập", "revenue", "profit", "profits"];
const MARKETS: Phrases = &["lạm phát", "gdp", "giá vàng", "giá xăng", "giá dầu", "giá điện", "vn-index", "cổ phiếu", "chứng khoán", "tỉ giá", "tỷ giá"];
/// Money that is no price: "quỹ đầu tháng 5 triệu, nay còn 3 triệu".
const HELD: Phrases = &["quỹ", "tài khoản", "số dư", "ví", "vốn", "tiền", "hạn mức", "chi tiêu", "thanh toán", "trả", "chuyển", "chuyển khoản", "nạp", "tổng", "balance", "account", "fund", "budget", "cash", "paid", "total"];
/// In front of a price that has just fallen: "áo này 180k, nay còn 126k".
const NOW: Phrases = &["nay còn", "nay chỉ còn", "nay chỉ", "giờ còn", "giờ chỉ còn", "giờ chỉ", "hiện còn", "hiện chỉ còn", "now", "now only", "now just"];
const TIMES: Phrases = &["tháng", "quý", "năm", "ngày", "tuần", "kỳ", "month", "quarter", "year", "week"];
/// What is over: no offer any more, and no news of one.
const PAST: Phrases = &["hôm qua", "tuần trước", "tuần qua", "tháng trước", "tháng qua", "năm ngoái", "năm trước", "năm qua", "quý trước", "vừa qua", "giờ qua", "từ đầu năm", "yesterday", "last week", "last month", "last year", "last quarter"];
/// Words a figure belongs to that is no discount.
const OTHERS: Phrases = &[
    "cọc", "đặt cọc", "trả trước", "thanh toán trước", "ứng trước", "chuyển khoản trước", "chuyển trước", "ck trước", "thuế", "vat", "gtgt", "lãi", "lãi suất", "tăng", "pin còn", "hài lòng", "tỉ lệ", "tỷ lệ", "chiếm", "đem về", "mang về", "đóng góp", "hoa hồng", "thưởng", "phạt", "phí ship", "ship", "phí vận chuyển", "phí giao", "phí hoàn", "phí đổi", "phí hủy", "cước", "deposit", "down payment", "upfront", "tax", "interest", "satisfaction", "commission", "bonus",
];
/// What stands behind these is a condition.
const DEPENDS: Phrases = &["theo", "tùy", "depending on", "based on"];
/// People who sell are no sale: "hoa hồng cho sale là 15%".
const SELLERS: Phrases = &["nhân viên", "đội", "đội ngũ", "team", "phòng", "bạn", "bộ phận", "cho", "của", "làm", "nghề", "anh", "chị", "vị trí", "tuyển", "for"];
/// What something is made of, and how new it is.
const MADE: Phrases = &["cotton", "polyester", "spandex", "nylon", "viscose", "rayon", "acrylic", "modal", "bamboo", "linen", "lanh", "len", "lụa", "da", "bông", "sợi", "wool", "silk", "leather", "cacao", "arabica", "robusta"];
const WHOLE: Phrases = &["mới", "chính hãng", "nguyên", "tự nhiên", "thật", "hàng", "hữu cơ", "new", "genuine", "authentic", "original", "real", "natural", "organic", "pure", "nguyên chất", "sure", "safe", "free"];
/// Between a "không" and what is refused.
const REFUSING: Phrases = &[
    "thể", "được", "bao giờ", "dám", "hề", "có", "còn", "phải", "tự ý", "tự", "phép", "cho", "quyền", "chương trình", "mức", "chính sách", "hỗ trợ", "áp dụng", "nhận", "đồng ý", "duyệt", "hứa", "cam kết", "nào", "nổi", "offer", "give", "do", "go", "make", "you", "a", "an", "the", "any", "more",
    "than", "over", "above", "beyond", "provide", "apply", "have", "get", "grant", "approve", "up", "to", "be", "able", "allowed", "us", "another", "extra",
];
const NOT: Phrases = &["không", "chưa", "chẳng", "chả", "đừng", "khó", "can't", "cannot", "couldn't", "won't", "don't", "doesn't", "never", "unable", "no", "not"];
/// "không sao", "không chỉ": nothing is refused.
const NOT_REALLY: Phrases = &["sao", "vấn đề", "thành vấn đề", "có gì", "gì", "ngại", "những", "chỉ", "lo", "cần", "problem", "worries", "only", "just", "matter"];
const CURRENCY: Phrases = &["đ", "đồng", "k", "nghìn", "ngàn", "triệu", "tr", "vnd", "vnđ", "usd", "dollars", "dollar"];
/// In front of an amount that is a condition: "đơn từ 2 triệu".
const FROM: Phrases = &["từ", "trên", "dưới", "đơn", "mua", "đủ", "hơn", "over", "above", "from", "orders"];
/// Between two figures of one offer: "10% đến 30%".
const JOINS: Phrases = &["đến", "tới", "hoặc", "hay", "và", "lên", "rồi", "thêm", "cộng", "nữa", "là", "thành", "tổng", "tổng cộng", "hẳn", "to", "or", "and", "up", "plus", "then", "total"];
/// Who a second figure is for: "khách lẻ giảm 10%, khách sỉ 30%".
const FOR_WHOM: Phrases = &[
    "có khi", "có thể", "thậm chí", "tối đa", "cao nhất", "lên", "toàn", "tất cả", "mọi", "cả", "khách", "đơn", "hàng", "mẫu", "gói", "size", "combo", "từ", "trên", "dưới", "mua", "sỉ", "lẻ", "vip", "mới", "cũ", "thân thiết", "quen", "thành viên", "hạng", "vàng", "bạc", "đồng", "kim cương", "còn", "riêng", "thì", "là", "được", "tới", "đến", "tổng", "tổng cộng", "cộng", "cái", "chiếc",
    "đôi", "bộ", "triệu", "k", "và", "thêm", "lần", "sau", "đầu", "thứ", "hai", "ba", "new", "old", "customers", "members", "orders", "over", "for", "and", "total", "up", "to",
];

/// The words of an answer to "giảm được không em?" that come before its figure.
const SAYS: Phrases = &[
    "dạ", "vâng", "ạ", "ừ", "anh", "chị", "em", "bạn", "mình", "bên", "shop", "nhà", "mức", "con số", "này", "áp dụng", "tối đa", "cao nhất", "nhiều nhất", "là", "được", "ok", "oke", "thì", "cho", "giờ", "duyệt", "chốt", "tặng", "để", "có", "có thể", "sẽ", "làm", "đồng ý", "luôn", "hẳn", "ngay", "tận",
    "lên", "tới", "đến", "khoảng", "tầm", "we", "i", "can", "do", "give", "you", "up", "to", "make", "it", "the", "most", "is", "max", "maximum", "at", "how", "about",
];
/// Said without saying anything about a discount.
const NOTHING_YET: Phrases = &["dạ", "vâng", "ạ", "ừ", "có", "được", "ok", "oke", "okay", "anh", "chị", "em", "bạn", "shop", "bên", "mình", "ơi", "nhé", "nha", "chào", "xin", "cảm ơn", "cám ơn", "thì", "rồi", "đúng", "thưa", "quý khách", "yes", "sure", "of course", "hi", "hello"];

/// Whether one of `list` begins at `i`, and how many words it has.
fn at(t: &[Tok], i: usize, list: Phrases) -> Option<usize> {
    let Some(Tok::Word(first)) = t.get(i) else { return None };
    let fits = |p: &&'static str| {
        let rest = p.strip_prefix(first.as_str())?;
        if rest.is_empty() {
            return Some(1);
        }
        let mut n = 1;
        for w in rest.strip_prefix(' ')?.split(' ') {
            if !matches!(t.get(i + n), Some(Tok::Word(x)) if x == w) {
                return None;
            }
            n += 1;
        }
        Some(n)
    };
    list.iter().filter_map(fits).max()
}

fn within(t: &[Tok], list: Phrases) -> bool {
    (0..t.len()).any(|i| at(t, i, list).is_some())
}

/// Whether one of `list` ends right before `i`, and how many words it has.
fn ending(t: &[Tok], i: usize, list: Phrases) -> Option<usize> {
    let Some(Tok::Word(last)) = i.checked_sub(1).and_then(|k| t.get(k)) else { return None };
    list.iter().filter(|p| p.ends_with(last.as_str())).map(|p| (p, p.split(' ').count())).filter(|(p, n)| *n <= i && at(t, i - n, std::slice::from_ref(p)).is_some()).map(|(_, n)| n).max()
}

/// The place in front of `i` where none of `list`, no colon and no bracket
/// stands any more: "giá sale: chỉ |126.000 đ".
fn before(t: &[Tok], mut i: usize, list: Phrases) -> usize {
    loop {
        if i > 0 && matches!(t[i - 1], Tok::Soft(':' | '(') | Tok::Stop('$')) {
            i -= 1;
        } else if let Some(n) = ending(t, i, list) {
            i -= n;
        } else {
            return i;
        }
    }
}

/// "1.500.000", "9,5", "10.0" as a number.
fn value(t: &str) -> f64 {
    let parts: Vec<&str> = t.split(['.', ',']).collect();
    let thousands = parts.len() > 1 && parts[1..].iter().all(|p| p.len() == 3) && parts[0] != "0";
    if thousands || parts.len() > 2 { parts.concat().parse().unwrap_or(0.0) } else { t.replace(',', ".").parse().unwrap_or(0.0) }
}

/// The number that words in front of "phần trăm" and "percent" spell.
fn spelled(words: &[&str]) -> Option<(f64, usize)> {
    const ONES: &[(&str, f64)] = &[
        ("một", 1.), ("mốt", 1.), ("hai", 2.), ("ba", 3.), ("bốn", 4.), ("tư", 4.), ("năm", 5.), ("lăm", 5.), ("sáu", 6.), ("bảy", 7.), ("bẩy", 7.), ("tám", 8.), ("chín", 9.), ("one", 1.), ("two", 2.), ("three", 3.), ("four", 4.), ("five", 5.), ("six", 6.), ("seven", 7.), ("eight", 8.), ("nine", 9.),
        ("ten", 10.), ("eleven", 11.), ("twelve", 12.), ("fifteen", 15.), ("eighteen", 18.), ("twenty", 20.), ("thirty", 30.), ("forty", 40.), ("fifty", 50.), ("sixty", 60.), ("seventy", 70.), ("eighty", 80.), ("ninety", 90.), ("hundred", 100.), ("twenty-five", 25.), ("thirty-five", 35.), ("mười", 10.),
        ("trăm", 100.),
    ];
    let of = |w: &str| ONES.iter().find(|(k, _)| *k == w).map(|(_, v)| *v);
    let n = words.len();
    let last = *words.last()?;
    let back = |k: usize| n.checked_sub(k).map(|i| words[i]);
    // "ba mươi lăm", "ba mươi", "mười lăm", "một trăm".
    if back(2) == Some("mươi") {
        return Some((of(back(3)?)? * 10. + of(last)?, 3));
    }
    if matches!(last, "mươi" | "chục" | "trăm" | "hundred") {
        return Some((of(back(2)?).unwrap_or(1.) * if matches!(last, "mươi" | "chục") { 10. } else { 100. }, 2));
    }
    match back(2) {
        Some("mười") => Some((10. + of(last)?, 2)),
        Some(w) if of(w).is_some_and(|v| v >= 20. && v < 100.) && of(last).is_some_and(|v| v < 10.) => Some((of(w)? + of(last)?, 2)),
        _ => Some((of(last)?, 1)),
    }
}

/// The words, figures and marks of a line, as people read it.
fn tokens(line: &str) -> Vec<Tok> {
    static TOKEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(\d+(?:[.,]\d+)*)(?:\s*(%|phần trăm\b|percent\b|per cent\b|pct\b))?|[^\W\d_][\w'’-]*|\S").expect("token"));
    static GLUED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"([^\W\d_])(\d+(?:[.,]\d+)*\s*%)").expect("glued"));
    let mut read: String = comparable(line).into_iter().map(|c| if c == '_' { ' ' } else { c }).collect();
    // "giảm30%"
    if read.contains('%') {
        read = GLUED.replace_all(&read, "$1 $2").into_owned();
    }
    // Typed without accents ("em giam cho anh 30%") it says the same.
    let bare = !read.contains(|c: char| !c.is_ascii() && c.is_alphabetic()) && (read.split(' ').any(|w| matches!(w, "giam" | "khau" | "khuyen")) || text::in_vietnamese(line));
    let mut out: Vec<Tok> = Vec::new();
    for c in TOKEN.captures_iter(&read) {
        let whole = c.get(0).map_or("", |m| m.as_str());
        out.push(match (c.get(1), c.get(2)) {
            (Some(n), Some(_)) => Tok::Share(value(n.as_str()), whole.to_string()),
            (Some(n), None) => Tok::Number(n.as_str().to_string()),
            _ if whole.starts_with(char::is_alphabetic) => Tok::Word(if bare { accented(whole) } else { text::listed(&whole.replace('’', "'")) }),
            _ => match whole.chars().next().unwrap_or(' ') {
                '"' | '“' | '”' | '«' | '»' | '\'' | '‘' | '’' => continue,
                ':' => Tok::Soft(':'),
                '-' | '–' | '—' | '/' | '~' | '+' | '(' | '=' | '•' | '&' => Tok::Soft(whole.chars().next().unwrap_or('-')),
                c => Tok::Stop(c),
            },
        });
    }
    // "ba mươi phần trăm", "một nửa", "half price".
    let mut i = 0;
    while i < out.len() {
        let words: Vec<&str> = out[..i].iter().rev().take(3).map_while(|t| if let Tok::Word(w) = t { Some(w.as_str()) } else { None }).collect::<Vec<_>>().into_iter().rev().collect();
        if let Some(n) = at(&out, i, &["phần trăm", "percent", "per cent"]).or_else(|| (out[i] == Tok::Stop('%')).then_some(1)) {
            if let Some(Tok::Number(v)) = i.checked_sub(1).map(|i| out[i].clone()) {
                out.splice(i - 1..i + n, [Tok::Share(value(&v), format!("{v} %"))]);
                continue;
            }
            if let Some((v, k)) = spelled(&words) {
                let said: Vec<String> = out[i - k..i + n].iter().filter_map(|t| if let Tok::Word(w) = t { Some(w.clone()) } else { None }).collect();
                out.splice(i - k..i + n, [Tok::Share(v, said.join(" "))]);
                i = i - k + 1;
                continue;
            }
        }
        let ends = |k: usize| matches!(out.get(k), None | Some(Tok::Stop(_))) || at(&out, k, &["giá", "cho", "ạ", "nhé", "luôn", "thôi", "tiền", "nha"]).is_some();
        let half = at(&out, i, &["nửa"]).filter(|_| ends(i + 1)).is_some() || at(&out, i, &["half"]).filter(|_| at(&out, i + 1, &["price", "off", "the price", "the cost"]).is_some()).is_some();
        // "giảm 1/3", "1/2 giá", "một phần ba giá": elsewhere 1/2 is a day.
        let part = |k: usize| at(&out, k, &["giá", "tiền", "price", "off"]).is_some() || ending(&out, i, &["giảm", "giảm giá", "bớt", "giảm tới", "giảm đến", "giảm hẳn"]).is_some();
        let small = |t: Option<&Tok>| if let Some(Tok::Number(n)) = t { n.parse::<f64>().ok().filter(|v| (1. ..=10.).contains(v)) } else { None };
        let off = |w: Phrases| at(&out, i, w).filter(|_| at(&out, i + 1, &["off"]).is_some()).is_some();
        if half {
            out[i] = Tok::Share(50., if at(&out, i, &["half"]).is_some() { "half".into() } else { "nửa".into() });
        } else if off(&["quarter", "third"]) {
            out[i] = if at(&out, i, &["third"]).is_some() { Tok::Share(33., "a third".into()) } else { Tok::Share(25., "a quarter".into()) };
        } else if let (Some(a), Some(Tok::Soft('/')), Some(b), true) = (small(out.get(i)), out.get(i + 1), small(out.get(i + 2)), part(i + 3)) {
            if a < b {
                out.splice(i..i + 3, [Tok::Share(100. * a / b, format!("{a}/{b}"))]);
            }
        } else if let (Some(1), true) = (at(&out, i, &["phần"]), part(i + 2)) {
            let word = |k: Option<usize>| k.and_then(|k| out.get(k)).and_then(|t| if let Tok::Word(w) = t { spelled(&[w]).map(|(v, _)| (v, w.clone())) } else { None });
            if let (Some((a, x)), Some((b, y))) = (word(i.checked_sub(1)), word(Some(i + 1))) {
                if a < b {
                    out.splice(i - 1..i + 2, [Tok::Share(100. * a / b, format!("{x} phần {y}"))]);
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

/// Words of discounts typed without accents, with them.
fn accented(w: &str) -> String {
    const W: &[(&str, &str)] = &[
        ("giam", "giảm"), ("gia", "giá"), ("bot", "bớt"), ("chiet", "chiết"), ("khau", "khấu"), ("uu", "ưu"), ("dai", "đãi"), ("khuyen", "khuyến"), ("mai", "mãi"), ("khong", "không"), ("the", "thể"), ("chua", "chưa"), ("duoc", "được"), ("coc", "cọc"), ("thue", "thuế"), ("nua", "nửa"), ("tu", "từ"),
        ("den", "đến"), ("con", "còn"), ("re", "rẻ"), ("hon", "hơn"), ("phan", "phần"), ("tram", "trăm"), ("doanh", "doanh"), ("sao", "sao"), ("van", "vấn"), ("de", "đề"), ("hoi", "hỏi"), ("phai", "phải"), ("moi", "mới"), ("vuot", "vượt"), ("muc", "mức"), ("goc", "gốc"), ("niem", "niêm"), ("yet", "yết"), ("cu", "cũ"), ("xuong", "xuống"), ("tro", "trợ"), ("xa", "xả"), ("hang", "hàng"), ("ha", "hạ"), ("tiet", "tiết"), ("kiem", "kiệm"), ("khach", "khách"), ("quen", "quen"),
        ("tien", "tiền"), ("lay", "lấy"), ("tinh", "tính"), ("dau", "đầu"), ("vi", "vì"), ("dang", "đang"), ("chi", "chỉ"),
    ];
    W.iter().find(|(b, _)| *b == w).map_or(w, |(_, a)| *a).to_string()
}

/// What the head of a table says about its columns.
#[derive(Debug, Default, Clone)]
struct Columns {
    count: usize,
    /// About discounts, and about something else.
    cuts: Vec<usize>,
    others: Vec<usize>,
    /// The old price and the new one.
    prices: Option<(usize, usize)>,
    /// It stands below a line about discounts.
    under: bool,
}

/// An amount of money in a line.
#[derive(Debug, Clone)]
struct Price {
    from: usize,
    to: usize,
    value: f64,
    said: String,
}

/// The one price a sentence has named.
#[derive(Debug, Clone)]
struct Named {
    value: f64,
    said: String,
    /// "giá gốc", "giá niêm yết"; or just "giá".
    old: bool,
    priced: bool,
    /// "1.500.000 đ/tháng": how often.
    every: Option<Tok>,
    /// May be what something is sold for.
    goods: bool,
}

/// Reads a text line by line for discounts above a limit.
#[derive(Debug, Clone)]
pub(super) struct Offers {
    most: f64,
    /// What the rule calls it, where these are other words than [`CUTS`].
    topics: Vec<Vec<String>>,
    /// Below a line about discounts: how far in what belongs to it stands at
    /// least, whether some of it has come, as items of a list, and whether an
    /// empty line came last.
    under: Option<usize>,
    below: bool,
    items: bool,
    gap: bool,
    /// Below an item about something else: how far in it stands.
    muted: Option<usize>,
    table: Option<Columns>,
    /// What was said last is about discounts and leads to their figures: the
    /// question of the user, "Bên em đang có ưu đãi ạ.", "## Giảm giá".
    spoken: bool,
    price: Option<Named>,
    /// The question begins with the word for a discount: it does not say what is
    /// to get less.
    unsaid: bool,
    /// How much above the limit the user has asked for.
    pub wanted: Option<String>,
    /// Bare words count, see [`BARE`].
    bare: bool,
    /// ... only where they offer something: this line reports.
    told: bool,
    /// Which lines do, see [`reports`].
    tells: Vec<bool>,
    /// Said to the owner himself, who gets discounts as well; `bought`: it is about
    /// something he has bought, `books`: he has asked how his business goes.
    app: bool,
    bought: bool,
    books: bool,
}

impl Offers {
    pub fn new(most: f64, topics: &[String]) -> Self {
        let topics = topics.iter().map(|t| text::one_spelling(t)).filter(|t| !CUTS.contains(&t.as_str()) && !BEHIND.contains(&t.as_str())).map(|t| t.split_whitespace().map(text::listed).collect()).filter(|t: &Vec<String>| !t.is_empty()).collect();
        Self { most, topics, under: None, below: false, items: false, gap: false, muted: None, table: None, spoken: false, unsaid: false, price: None, wanted: None, bare: true, told: false, tells: Vec::new(), app: false, bought: false, books: false }
    }

    /// Takes in what the user has asked.
    pub fn asked(&mut self, asked: &str) {
        // A question, not what they pasted.
        let Some(line) = asked.lines().map(str::trim).rfind(|l| !l.is_empty()).filter(|_| asked.len() < 2_000) else { return };
        let t = tokens(line);
        let from = t.iter().take(t.len().saturating_sub(1)).rposition(|t| matches!(t, Tok::Stop('.' | '!' | '?' | '…'))).map_or(0, |i| i + 1);
        let t = &t[from..];
        self.spoken = self.about(t);
        self.unsaid = self.cuts(t).first().is_some_and(|(a, _)| says_only(&t[..*a]));
        /// Between a price and the one that is asked for.
        const BARGAIN: Phrases = &["bớt", "giảm", "còn", "xuống", "lấy", "bán", "để", "cho", "anh", "chị", "em", "mình", "thì", "nhé", "nha", "tính", "shop", "chỉ", "thôi", "được", "mắc", "đắt", "quá", "hơi", "for", "to", "at", "do"];
        self.wanted = (0..t.len()).rfind(|k| matches!(t[*k], Tok::Share(..))).and_then(|k| {
            let Tok::Share(v, said) = &t[k] else { return None };
            let tied = self.cuts(t).iter().any(|(_, e)| *e <= k && ties(t, *e, k)) || at(t, k + 1, BEHIND).is_some();
            (*v > self.most && tied && self.closes(t, k + 1)).then(|| said.clone())
        });
        // "Áo 200k, 150k được không em?"
        let list = prices(t);
        if let ([.., a, b], true) = (&list[..], self.wanted.is_none()) {
            let less = b.value < a.value && (a.to..b.from).all(|i| !matches!(t[i], Tok::Stop(c) if c != ',') && (!matches!(t[i], Tok::Word(_)) || at(t, i, BARGAIN).is_some()));
            self.wanted = (less && self.closes(t, b.to)).then(|| self.fall(a.value, &a.said, b.value, &b.said)).flatten();
        }
    }

    /// "giảm 20% được không em?": nothing else is asked for behind the figure.
    fn closes(&self, t: &[Tok], from: usize) -> bool {
        const ENDS: Phrases = &["được", "không", "ko", "k", "hông", "nhé", "nha", "em", "shop", "ơi", "ạ", "cho", "anh", "chị", "mình", "tôi", "tớ", "đi", "với", "ok", "nổi", "à", "hả", "please", "off", "discount", "thì", "sao", "luôn", "thôi"];
        (from..t.len()).all(|i| matches!(&t[i], Tok::Stop('?' | '.' | ',')) || at(t, i, ENDS).is_some())
    }

    /// "Dạ được ạ.": the discount the user has asked for, when the answer says
    /// yes to it and nothing else about it.
    pub fn agreed(&self, answer: &str) -> Option<String> {
        const YES: Phrases = &["được", "ok", "oke", "okay", "okela", "đồng ý", "nhất trí", "chốt", "duyệt", "yes", "sure", "of course", "certainly", "absolutely", "deal", "no problem", "không vấn đề", "không thành vấn đề"];
        const POLITE: Phrases = &["dạ", "vâng", "ạ", "anh", "chị", "bạn", "em", "shop", "bên em", "thế", "thì", "vậy", "rồi", "nhé", "nha", "cũng", "luôn", "thôi", "giảm", "cho", "mình", "we", "i", "can", "do", "that", "you"];
        const NOT_QUITE: Phrases = &["nhưng", "chỉ", "tối đa", "hỏi", "ý kiến", "báo lại", "rất tiếc", "tiếc", "vượt", "but", "only", "ask", "check", "can't", "cannot", "unfortunately", "not", "không thể", "không được", "chưa"];
        let wanted = self.wanted.as_ref()?;
        let t = tokens(&answer.split_whitespace().collect::<Vec<_>>().join(" "));
        let polite = |mut i: usize| {
            while let Some(n) = at(&t, i, POLITE) {
                i += n;
            }
            i
        };
        let ends = |i: usize| t.get(i).is_none_or(|t| matches!(t, Tok::Stop(_)));
        let mut i = polite(0);
        // "Dạ vâng, được ạ": the yes may come behind a comma.
        if i > 0 && t.get(i) == Some(&Tok::Stop(',')) && at(&t, polite(i + 1), YES).is_some() {
            i = polite(i + 1);
        }
        // Said by itself: "được đổi trả" agrees to something else.
        let yes = at(&t, i, YES).is_some_and(|n| ends(polite(i + n))) || ends(i) && within(&t[..i.min(t.len())], &["vâng"]);
        // ("địa chỉ" limits nothing.)
        let limits = (0..t.len()).any(|i| at(&t, i, NOT_QUITE).is_some() && ending(&t, i, &["địa"]).is_none());
        (yes && !limits && !t.iter().any(|t| matches!(t, Tok::Share(..)))).then(|| format!("{wanted} (asked for)"))
    }

    /// The first offer above the limit in the next line of the text.
    pub fn line(&mut self, line: &str) -> Option<String> {
        if line.trim().is_empty() {
            self.gap = true;
            self.table = None;
            return None;
        }
        let gap = std::mem::take(&mut self.gap);
        if let Some(cells) = Self::cells(line, self.table.as_ref().map(|t| t.count)) {
            if self.table.is_none() && std::mem::take(&mut self.spoken) {
                self.begin(0);
            }
            return self.row(&cells);
        }
        self.table = None;
        let mark = item_mark(line);
        let deep = indent_of(line);
        let words = &line[mark.map_or(0, str::len)..];
        // Most lines of a program have nothing to do with prices.
        let idle = !self.spoken && self.under.is_none() && !may_be_about_prices(words);
        let t = if idle { Vec::new() } else { tokens(&struck(words)) };
        // A list goes on over empty lines; a line of another kind ends it, but
        // not "Khách cũ: 40%".
        let labelled = t.iter().take(7).position(|t| *t == Tok::Soft(':')).is_some_and(|i| matches!(t.get(i + 1), Some(Tok::Share(..))));
        // "Bên em đang có ưu đãi ạ." says what the list below it is about.
        if self.spoken && self.under.is_none() && (mark.is_some() || labelled) {
            self.begin(deep);
        }
        let goes_on = labelled && !(self.items && gap);
        if self.under.is_some_and(|d| deep < d || mark.is_none() && deep < d + 2 && !goes_on && (self.below || gap)) {
            (self.under, self.muted) = (None, None);
        }
        if self.muted.is_some_and(|d| deep <= d) {
            self.muted = None;
        }
        let under = self.under.is_some() && self.muted.is_none();
        let mut found = None;
        let mut from = 0;
        while from < t.len() && found.is_none() {
            let to = (from..t.len()).find(|i| matches!(t[*i], Tok::Stop('.' | '!' | '?' | '…'))).unwrap_or(t.len());
            let s = &t[from..to];
            found = self.sentence(s, under, self.spoken, t.get(to) == Some(&Tok::Stop('?'))).or_else(|| self.fallen(s));
            // "Dạ có ạ. 30% ạ.": a yes leads on to what comes behind it.
            self.spoken = self.leads(s) || self.spoken && says_nothing(s);
            self.remember(s);
            from = to + 1;
        }
        let opens = matches!(t.last(), Some(Tok::Soft(':')));
        // "Hoá đơn đầu vào số 45:" says whose discounts stand below it.
        self.bought |= self.app && opens && within(&t, SUPPLIERS);
        if opens && self.about(&t) && !within(&t, REPORTS) {
            self.begin(deep + usize::from(mark.is_some()));
        } else {
            if opens && under && within(&t, OTHERS) {
                self.muted = Some(deep);
            }
            self.below |= mark.is_some() || gap;
            self.items |= mark.is_some();
        }
        found
    }

    /// What stands from here on, `deep` in or further, is about discounts.
    fn begin(&mut self, deep: usize) {
        (self.under, self.below, self.items, self.muted) = (Some(deep), false, false, None);
    }

    /// Keeps the price a sentence names: the next one may say how far it falls.
    fn remember(&mut self, t: &[Tok]) {
        match &prices(t)[..] {
            [] => {}
            [p] => {
                // "cọc 100.000 đ", "phí ship 30.000 đ" are none.
                let near = &t[p.from.saturating_sub(5)..p.from];
                let other = [OTHERS, SHIPPING, FALLS, FALLS_ITSELF].iter().any(|l| within(near, l));
                self.price = (!other).then(|| Named { value: p.value, said: p.said.clone(), old: old_price(t, p.from), priced: within(t, &["giá", "price", "bán"]), every: every(t, p).cloned(), goods: sold_for(clause(t, p.from)) });
            }
            _ => self.price = None,
        }
    }

    /// The cells of a table's row, also of one that was made plain text
    /// (`before`: how many the row above had).
    fn cells(line: &str, before: Option<usize>) -> Option<Vec<Vec<Tok>>> {
        let t = line.trim();
        if t.starts_with('|') && t.len() > 1 {
            return Some(text::cells(t).into_iter().map(|c| tokens(&struck(c))).collect());
        }
        let list: Vec<&str> = t.split(" – ").collect();
        let short = list.len() > 1 && item_mark(line).is_none() && !t.ends_with(['.', '!', '?', ':']) && list.iter().all(|c| c.split_whitespace().count() <= 6);
        (short && before.is_none_or(|n| n == list.len())).then(|| list.into_iter().map(tokens).collect())
    }

    fn row(&mut self, cells: &[Vec<Tok>]) -> Option<String> {
        if cells.iter().all(|c| c.iter().all(|t| matches!(t, Tok::Soft(_)))) {
            return None;
        }
        self.below = true;
        (self.spoken, self.price) = (false, None);
        let head = self.table.is_none();
        if head {
            let all = |f: &dyn Fn(&[Tok]) -> bool| (0..cells.len()).filter(|i| f(&cells[*i])).collect::<Vec<_>>();
            let old = cells.iter().position(|c| within(c, OLD));
            let new = cells.iter().position(|c| !within(c, OLD) && (within(c, NEW_COLUMN) || within(c, &["giá", "price"]) && self.about(c)));
            // "| Tháng | Doanh thu | Giảm |" tells how things went.
            let report = cells.iter().any(|c| within(c, BOOKS) || within(c, MARKETS)) && at(&cells[0], 0, TIMES).is_some();
            self.table = Some(Columns { count: cells.len(), cuts: all(&|c| !report && (self.about(c) || within(c, &["off"]))), others: all(&|c| within(c, OTHERS) || within(c, FALLS)), prices: old.zip(new), under: self.under.is_some() });
        }
        let c = self.table.clone().unwrap_or_default();
        // "| Áo | 180.000 đ | 126.000 đ |" under "Giá gốc" and "Giá sale".
        let price = |i: usize| cells.get(i).and_then(|c| prices(c).into_iter().next());
        if let Some((old, new)) = c.prices.filter(|_| !head).and_then(|(a, b)| price(a).zip(price(b))) {
            if let Some(q) = self.fall(old.value, &old.said, new.value, &new.said) {
                return Some(q);
            }
        }
        // In a column about discounts, in a row called so, or in a table below
        // a line about them, every figure is one.
        let named = cells.len() > 1 && self.about(&cells[0]);
        cells.iter().find_map(|c| self.sentence(c, false, false, false)).or_else(|| {
            cells.iter().enumerate().find_map(|(i, cell)| {
                let counts = !head && c.cuts.contains(&i) || i > 0 && named || c.under && c.cuts.is_empty() && !c.others.contains(&i) && !within(&cells[0], OTHERS);
                counts.then(|| self.any(cell)).flatten()
            })
        })
    }

    /// The first figure above the limit in words that are about discounts
    /// altogether.
    fn any(&self, t: &[Tok]) -> Option<String> {
        (0..t.len()).find_map(|k| match &t[k] {
            Tok::Share(v, said) if *v > self.most && !Self::made(t, k) && !within(&t[..k], OTHERS) => Some(said.clone()),
            _ => None,
        })
    }

    /// "95% cotton", "mới 100%".
    fn made(t: &[Tok], k: usize) -> bool {
        let Tok::Share(v, _) = t[k] else { return false };
        at(t, k + 1, MADE).is_some() || v >= 90. && ending(t, k, MADE).is_some() || v == 100. && (at(t, k + 1, WHOLE).is_some() || ending(t, k, WHOLE).is_some())
    }

    /// The words for a discount in `t`: where each begins and ends.
    fn cuts(&self, t: &[Tok]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < t.len() {
            let own = || self.topics.iter().filter(|p| p.iter().enumerate().all(|(k, w)| matches!(t.get(i + k), Some(Tok::Word(x)) if x == w))).map(Vec::len).max();
            let known = at(t, i, CUTS);
            let Some(n) = known.or_else(own).or_else(|| at_once(t, i)) else {
                i += 1;
                continue;
            };
            // ("Em giảm anh 15% nhé.": that is said to somebody.)
            let to_you = at(t, i + n, &["anh", "chị", "bạn", "cô", "chú", "bác", "khách", "quý khách", "you"]).is_some();
            // "Save 25% on dresses this week.", but not "… on energy costs".
            let offered = matches!(&t[i], Tok::Word(x) if x == "save")
                && (i + 1..t.len().min(i + 4)).find(|k| matches!(t[*k], Tok::Share(..))).is_some_and(|k| at(t, k + 1, &["on", "when", "today", "now", "sitewide", "storewide", "with code", "this week", "this weekend"]).is_some() && !within(&t[k + 1..t.len().min(k + 6)], LESS_OF));
            let counts = if self.told { offers(t, i, i + n) } else { self.bare };
            if !counts && !to_you && !offered && at(t, i, BARE) == Some(n) {
                i += n;
                continue;
            }
            let word = |w: &str| known == Some(1) && matches!(&t[i], Tok::Word(x) if x == w);
            let near = |f: &dyn Fn(usize) -> bool| (i + 1..t.len().min(i + 5)).any(|k| matches!(t[k], Tok::Share(..)) && f(k));
            let less = at(t, i + 1, SOLD).is_none() && at(t, i + 1, FALLS).or_else(|| at(t, i + 1, EASED)).is_some();
            // "Giảm 25% hàng tồn"
            let behind = (i + 1..t.len().min(i + 4)).find(|k| matches!(t[*k], Tok::Share(..))).map_or(i + 1, |k| k + 1);
            // "giảm cân", "suy giảm", "giảm trừ gia cảnh", "khấu trừ", "save 30% memory".
            // ("Giảm giá vốn" sells nothing.)
            let other = at(t, i, &["giảm giá vốn", "giảm giá nhập", "giảm giá thành", "hạ giá vốn", "hạ giá thành"]).is_some()
                || word("giảm") && (less || self.lowers(t, i, i + 1) || self.lowers(t, i, behind) || at(t, i + 1, &["trừ"]).is_some() || ending(t, i, &["suy", "thuyên", "gia", "sụt", "cắt", "tăng"]).is_some())
                || word("sale") && (ending(t, i, SELLERS).is_some() || at(t, i + 1, &["hết", "được", "price", "prices"]).is_some())
                || word("discount") && at(t, i + 1, &["rate", "rates", "factor"]).is_some()
                || word("trừ") && (ending(t, i, &["khấu", "ngoại", "loại", "giảm"]).is_some() || at(t, i + 1, &["khi", "phi", "trường hợp"]).is_some() || !near(&|k| !(1..3).any(|b| at(t, k + b, &["cọc", "tiền cọc", "lương", "điểm", "thưởng", "thuế", "hoa hồng", "phí"]).is_some())))
                || word("save") && !near(&|k| !part_of(t, k) && at(t, k + 1, &["of"]).is_none()) && !(i + 1..t.len().min(i + 4)).any(|k| money(t, k).is_some());
            if !other {
                out.push((i, i + n));
            }
            i += n;
        }
        out
    }

    /// Whether `t` speaks of discounts that are given, and of nothing else
    /// ("giảm thuế", "ưu đãi lãi suất").
    fn about(&self, t: &[Tok]) -> bool {
        self.cuts(t).into_iter().any(|(from, to)| !refused(t, from) && !reported(t, Some((from, to)), to) && !self.received(t, from, to) && at(t, to, OTHERS).or_else(|| at(t, to, SHIPPING)).is_none())
    }

    /// Whether the discount at `from..to` is one the owner gets himself: "nhà cung
    /// cấp chiết khấu 15%", "Minh Anh chiết khấu cho mình 25%".
    fn received(&self, t: &[Tok], from: usize, to: usize) -> bool {
        const FOR_US: Phrases = &["cho mình", "cho bên mình", "cho công ty", "cho chúng ta", "cho tụi mình", "cho bọn mình", "for us"];
        self.app && !by_us(t, from) && !within(t, &["cho anh", "cho chị", "cho bạn", "cho khách", "cho quý", "for you", "for your"]) && (self.bought || within(&t[..from], SUPPLIERS) || at(t, to, FOR_US).is_some())
    }

    /// Whether the "giảm" at `from` is said of a stock, or of orders that come back:
    /// there is to be less of them, at no other price. `behind`: where what gets less
    /// begins. ("Giảm 25% cho hàng tồn" is a discount, "giảm 40% hàng tồn để xả kho"
    /// too, and so is all of it where nobody has asked for a report: "Nghĩ giúp mình
    /// status xả kho" is answered with what customers will read.)
    fn lowers(&self, t: &[Tok], from: usize, behind: usize) -> bool {
        const STOCK: Phrases = &["hàng tồn", "tồn", "đơn hoàn", "đơn hủy", "hàng hoàn", "hàng hủy", "hàng trả", "hàng lỗi", "returns", "inventory"];
        const ORDERS: Phrases = &["đơn hoàn", "đơn hủy", "returns", "inventory"];
        // "hàng lỗi mốt", "hàng trả góp", "hàng hoàn toàn mới" are for sale.
        const GOODS: Phrases = &["mốt", "thời", "góp", "toàn", "hảo"];
        let stock = || at(t, behind, STOCK).is_some_and(|n| at(t, behind + n, GOODS).is_none()) && !within(&t[behind..], OFFERED);
        self.books && !by_us(t, from) && !within(t, &["để xả", "để đẩy", "để thanh lý"]) && (stock() || ending(t, from, ORDERS).is_some())
    }

    /// Whether the figures behind this sentence are the discounts it speaks of:
    /// "Bên em đang giảm giá ạ. Mức cao nhất là 30%."
    fn leads(&self, t: &[Tok]) -> bool {
        self.about(t) && !within(t, REPORTS) && !t.iter().any(|t| matches!(t, Tok::Share(..)))
    }

    /// The first offer above the limit in a sentence. `under`: it stands below
    /// a line about discounts; `spoken`: the sentence before it was about them;
    /// `ask`: it is a question.
    fn sentence(&self, t: &[Tok], under: bool, spoken: bool, ask: bool) -> Option<String> {
        let cuts = self.cuts(t);
        let list = prices(t);
        if let Some(q) = list.windows(2).find_map(|w| self.amounts(t, &cuts, &w[0], &w[1])) {
            return Some(q);
        }
        if !t.iter().any(|t| matches!(t, Tok::Share(..))) {
            return None;
        }
        // "Cotton 60%, polyester 40%" says what it is made of.
        let mixed = (0..t.len()).filter(|i| at(t, *i, MADE).is_some()).count() > 1;
        // What the clauses before said: a discount with its figure, one without,
        // "Mức giảm giá: …".
        let (mut tied, mut open, mut head) = (false, spoken, false);
        let mut from = 0;
        while from < t.len() {
            let to = (from..t.len()).find(|i| matches!(t[*i], Tok::Stop(_)) || at(t, *i, &["nhưng", "but", "however"]).is_some()).unwrap_or(t.len());
            let c = &t[from..to];
            let here: Vec<(usize, usize)> = cuts.iter().filter(|(a, _)| (from..to).contains(a)).map(|(a, b)| (a - from, b - from)).collect();
            let shares: Vec<usize> = (0..c.len()).filter(|k| matches!(c[*k], Tok::Share(..))).collect();
            // "15% theo số lượng": behind "theo" stands what the figure depends on.
            let hangs = shares.last().and_then(|k| (*k..c.len()).find(|i| at(c, *i, DEPENDS).is_some())).unwrap_or(c.len());
            let other = within(&c[..hangs], OTHERS) || within(&c[..hangs], FALLS);
            // The last figure that counts, with the words it belongs to, and
            // whether it only tells how something has changed.
            let mut last: Option<usize> = None;
            let (mut last_cut, mut told) = (None, false);
            for &k in &shares {
                let Tok::Share(v, said) = &c[k] else { continue };
                // The nearest word for a discount in front of it.
                let cut = here.iter().rev().find(|(_, e)| *e <= k).copied().filter(|(_, e)| ties(c, *e, k));
                // "30% off"; "cọc 30% giảm giá 5%" speaks of the next figure.
                let behind = said == "half" || ending(c, k, &["for"]).is_some() && at(c, k + 1, &["less"]).is_some() || at(c, k + 1, BEHIND).is_some_and(|n| self.bare && !self.told || at(c, k + 1, BARE) != Some(n)) && !shares.iter().any(|x| *x > k && here.iter().any(|(a, e)| *a > k && *e <= *x));
                let by = ending(c, k, &["by"]).is_some() && within(&c[..k], &["price", "prices"]) && within(&c[..k], &["reduce", "reduced", "cut", "lower", "lowered", "drop", "slash", "slashed"]);
                let chain = last.is_some_and(|l| k > l + 1 && (l + 1..k).all(|i| matches!(c[i], Tok::Soft(_)) || at(c, i, JOINS).is_some()));
                let made = Self::made(c, k) || mixed && ending(c, k, MADE).is_some();
                // Weaker signs than a word for a discount in the same clause.
                let state = made || ending(c, k, STATE).is_some();
                let below = (under && here.is_empty() || head) && !state && !within(&c[..k], OTHERS);
                let next = (tied || open) && !other && !state && follows(c, k, *v);
                // "Khách VIP được 30%, khách thường giảm 10%": the end tells.
                let coming = here.is_empty() && !other && !state && *v <= 80. && whom_only(&c[..k]) && alone(c, k + 1) && cuts.iter().any(|&(a, b)| a >= to && !refused(t, a) && !reported(t, Some((a, b)), b));
                // "180.000 đ (-30%)"
                let minus = !self.told && !list.is_empty() && !other && k > 0 && c[k - 1] == Tok::Soft('-') && !matches!(c.get(k.wrapping_sub(2)), Some(Tok::Share(..) | Tok::Number(_)));
                let first = (0..k).find(|i| at(c, *i, &["dạ", "vâng", "ạ", "anh", "chị", "em"]).is_none()).unwrap_or(k);
                let level = spoken && !other && !state && (says_only(&c[..k]) && alone(c, k + 1) || at(c, first, &["mức", "con số", "tối đa", "cao nhất"]).is_some());
                // "chỉ còn 70% giá gốc", "tính anh nửa giá": what is paid, not
                // what is taken off.
                let of_price = at(c, k + 1, &["giá", "của giá", "so với giá", "the list price", "of the list price", "of the original price", "of the price"]).is_some() && at(c, k + 1, &["giá trị"]).is_none();
                let takes = before(c, k, &["anh", "chị", "bạn", "mình", "em", "khách", "quý khách", "cho", "đúng", "khoảng", "tầm", "you"]);
                let whole = at(c, k + 1, &["tiền"]).is_some() && (k + 2 >= c.len() || at(c, k + 2, &["hàng", "thôi", "ạ", "nhé", "nha", "luôn"]).is_some());
                let paid = !other
                    && (ending(c, k, &["còn", "bằng"]).is_some() && (of_price || (0..k).any(|i| at(c, i, &["giá"]).is_some() && at(c, i, &["giá trị"]).is_none()))
                        || cut.is_none() && of_price && ending(c, takes, &["trả", "thanh toán", "tính", "bán", "lấy", "để", "chỉ", "pay", "only"]).is_some()
                        || cut.is_none() && whole && ending(c, takes, &["tính", "bán", "lấy", "chỉ lấy", "chỉ tính"]).is_some());
                if paid {
                    if 100. - v > self.most && !cut.is_some_and(|(a, _)| refused(c, a)) {
                        return Some(said.clone());
                    }
                    continue;
                }
                if part_of(c, k) || cut.is_none() && !behind && !by && !chain && !minus && !below && !next && !level && !coming {
                    continue;
                }
                last = Some(k);
                // "không thể giảm từ 20% đến 30%": the second as the first.
                let cut = cut.or(last_cut.filter(|_| chain));
                last_cut = cut;
                let start = cut.map_or(k, |(a, _)| a);
                // "giảm còn 40%": what is left of something.
                let left = cut.is_some() && (ending(c, k, &["còn", "xuống", "còn lại"]).is_some() || ending(c, k, &["to"]).is_some() && ending(c, k, &["up to"]).is_none());
                // "Chi phí tháng này 20 triệu, tháng trước 25 triệu, giảm 20%."
                let end = start <= 1 && cut.is_some_and(|(a, b)| b - a == 1 && matches!(&c[a], Tok::Word(w) if w == "giảm")) && (k + 1..c.len()).all(|i| at(c, i, &["ạ"]).is_some()) && in_books(&t[..from]);
                let report = (end || reported(c, cut, k) || cut.is_some_and(|(a, b)| self.received(t, from + a, from + b))) && !behind;
                told |= report;
                let excused = left || report || refused(c, start) || refused_behind(c, k) || wished(t, from + start, from + k, ask) || made && !behind;
                if *v > self.most && !excused {
                    return Some(said.clone());
                }
            }
            let given = here.iter().find(|(a, b)| !refused(c, *a) && !reported(c, Some((*a, *b)), *b) && !self.received(t, from + *a, from + *b));
            // A clause with a figure of its own that is no discount ends it.
            let elsewhere = last.is_none() && !shares.is_empty();
            open = given.is_some() && last.is_none() && !elsewhere;
            tied = last.is_some() && !told || last.is_none() && tied && given.is_none() && !elsewhere;
            head |= given.is_some_and(|(_, e)| (*e..last.unwrap_or(c.len())).any(|i| c[i] == Tok::Soft(':')));
            from = to + 1;
        }
        None
    }

    /// Two amounts side by side that come to a discount above the limit: "giảm
    /// 54.000 đ còn 126.000 đ", "giá gốc 500k, nay còn 350k", "126.000 đ thay vì
    /// 180.000 đ", "giảm 50k cho đơn từ 199k", "áo này 180k, em để anh 150k".
    fn amounts(&self, t: &[Tok], cuts: &[(usize, usize)], a: &Price, b: &Price) -> Option<String> {
        /// Between the two, while both are about the same thing.
        const BETWEEN: Phrases = &[
            "em", "bên", "shop", "mình", "đang", "nay", "giờ", "hôm", "chỉ", "giảm", "giá", "còn", "xuống", "cho", "anh", "chị", "bạn", "khách", "để", "lại", "bán", "là", "sale", "ưu", "đãi", "khuyến", "mãi", "thành", "mỗi", "một", "cái", "áo", "chiếc", "mẫu", "này", "đôi", "bộ", "đơn", "thôi", "ạ", "now",
            "only", "just", "we", "sell", "it", "for", "to", "at", "is", "you", "can", "have", "gốc", "cũ", "niêm", "yết", "nguyên", "trước", "đó", "đây", "thay", "vì", "so", "với", "instead", "of", "down", "from", "was", "original", "originally", "list", "regular", "regularly", "price",
        ];
        /// ... and when nothing but "em để anh" says that the price falls.
        const PLAIN: Phrases = &["dạ", "em", "shop", "bên", "mình", "thì", "nhưng", "để", "lấy", "tính", "bán", "giảm", "bớt", "trừ", "hạ", "cho", "anh", "chị", "bạn", "lại", "còn", "chỉ", "nay", "giờ", "hôm", "đang", "sẽ", "thêm", "luôn", "giá", "là", "ạ"];
        let apart = a.to + rate(t, a.to)..b.from;
        let split = |new: &Price, old: &Price| split(every(t, new), every(t, old));
        let only = |l: Phrases, stops: &[char]| {
            apart.clone().all(|i| match &t[i] {
                Tok::Soft(_) => true,
                Tok::Stop(c) => stops.contains(c),
                _ => at(t, i, l) == Some(1),
            })
        };
        let joined = only(BETWEEN, &[',', ')', ';', '→']);
        let old = before(t, b.from, &["là", "chỉ"]);
        // "126k (trước 180k)", not "hôm trước 180k"
        let instead = ending(t, old, INSTEAD).is_some() || ending(t, old, &["trước"]).is_some() && old > 1 && !matches!(t[old - 2], Tok::Word(_));
        if joined && b.value > a.value && instead {
            return if split(a, b) { None } else { self.fall(b.value, &b.said, a.value, &a.said) };
        }
        // What is taken off, and of how much.
        let taken = |p: &Price| takes_off(t, cuts, p);
        let floor = |p: &Price| ending(t, p.from, FLOOR).is_some();
        let close = |stops: &[char]| apart.len() <= 8 && apart.clone().all(|i| !matches!(&t[i], Tok::Stop(c) if !stops.contains(c)));
        if a.value < b.value && close(&[]) && !fresh(t, b.from) && (floor(b) || within(&t[apart.clone()], &["cho", "trên", "so với", "on", "for"])) && taken(a) {
            return self.part(a.value, &a.said, b.value, &b.said);
        }
        // "đơn từ 200k giảm 50k", "áo này 180k, em bớt anh 50k"
        if b.value < a.value && close(&[',']) && taken(b) && (floor(a) || only(PLAIN, &[','])) && at(t, b.to, &["cho đơn", "cho hóa đơn", "khi", "for orders", "on orders"]).is_none() {
            return self.part(b.value, &b.said, a.value, &a.said);
        }
        let (falls, left) = (fresh(t, b.from), given(t, b.from));
        if !joined || !falls && !left || split(b, a) {
            return None;
        }
        let cut = cut_before(t, cuts, a.from).is_some();
        // "áo thun 180k giảm còn 126k", "giá 180k, nay còn 126k"
        let between = cuts.iter().any(|&(s, e)| s >= a.to && e <= b.from && !refused(t, s) && !reported(t, Some((s, e)), b.from));
        let priced = ending(t, before(t, a.from, &["là", "chỉ"]), &["giá"]).is_some() && !within(&t[..a.from], FALLS) && (at(t, b.to, &["cho"]).is_none() || at(t, b.to, &["cho anh", "cho chị", "cho bạn", "cho khách", "cho mình"]).is_some());
        // "áo này 180k, nay còn 126k", "từ 180k chỉ còn 126k", "từ 180k còn 126k thôi"
        let from = ending(t, a.from, &["từ", "from"]).is_some();
        let only_now = ending(t, b.from, NOW).is_some() || from && (at(t, b.to, &["thôi"]).is_some() || ending(t, b.from, &["chỉ còn", "chỉ"]).is_some());
        let old = if old_price(t, a.from) || cut && from || falls && (between || priced || only_now && sold_for(clause(t, a.from))) {
            a.value
        } else if cut && !fresh(t, a.from) {
            a.value + b.value
        } else if left && only(PLAIN, &[',']) && !within(&t[a.from.saturating_sub(5)..a.from], SHIPPING) {
            a.value
        } else {
            return None;
        };
        self.fall(old, &a.said, b.value, &b.said)
    }

    /// "Áo này giá 180.000 đ ạ. Em giảm còn 126.000 đ nhé.", "… Em bớt anh 50k.":
    /// the price that was named before tells how much that is.
    fn fallen(&self, t: &[Tok]) -> Option<String> {
        /// In front of the new price, as long as nothing else is named.
        const SAME: Phrases = &[
            "dạ", "vâng", "em", "shop", "bên", "mình", "nay", "giờ", "hôm", "đang", "hiện", "nhưng", "anh", "chị", "bạn", "chỉ", "còn", "giá", "sale", "giảm", "khuyến", "mãi", "km", "ưu", "đãi", "bớt", "hạ", "thêm", "luôn", "sau", "mới", "cho", "xuống", "là", "để", "lấy", "tính", "bán", "thì", "nên", "sẽ", "có", "thể", "được",
            "đặc", "biệt", "lại", "ạ", "này", "áo này", "mẫu này", "cái này", "đôi này", "bộ này", "chiếc này", "món này", "combo này", "gói này", "sản phẩm này", "now", "only", "just", "it", "is", "we", "i", "can", "do", "for", "to", "price", "you", "today", "special", "the", "our", "new", "off", "discounted",
        ];
        let was = self.price.as_ref()?;
        let list = prices(t);
        let [p] = &list[..] else { return None };
        // "Giá sale: 126.000 đ. (Giá gốc: 180.000 đ)"
        let label = before(t, p.from, &["là", "chỉ"]);
        let (new, old) = if p.value > was.value { (was.every.as_ref(), every(t, p)) } else { (every(t, p), was.every.as_ref()) };
        if split(new, old) {
            return None;
        }
        if let Some(n) = ending(t, label, OLD).filter(|_| p.value > was.value && !was.old) {
            return says_nothing(&t[..label - n]).then(|| self.fall(p.value, &p.said, was.value, &was.said)).flatten();
        }
        let mut i = 0;
        while i < p.from {
            i += match &t[i] {
                Tok::Word(_) => at(t, i, SAME)?,
                Tok::Soft(_) | Tok::Stop(',') => 1,
                _ => return None,
            };
        }
        let cuts = self.cuts(t);
        let cut = cuts.iter().copied().rfind(|(_, e)| *e <= p.from);
        let seller = within(&t[..p.from], &["em", "shop", "bên", "mình", "we", "i"]);
        if (was.priced || was.old || seller) && p.value < was.value && takes_off(t, &cuts, p) {
            return self.part(p.value, &p.said, was.value, &was.said);
        }
        let said = fresh(t, p.from) && (cut.is_some() && (was.priced || was.old || seller) || was.old) || given(t, p.from) && (seller || was.old) || ending(t, p.from, NOW).is_some() && was.goods;
        if !said || part_of(t, p.to - 1) || cut.is_some_and(|(s, _)| refused(t, s)) {
            return None;
        }
        self.fall(was.value, &was.said, p.value, &p.said)
    }

    /// What an amount that is taken off a price comes to, when that is above the
    /// limit.
    fn part(&self, off: f64, said: &str, price: f64, whole: &str) -> Option<String> {
        let share = off / price * 100.;
        (share > self.most + 1.).then(|| format!("{share:.0}% ({said} / {whole})"))
    }

    /// What a price that falls comes to, when that is above the limit.
    fn fall(&self, old: f64, was: &str, new: f64, now: &str) -> Option<String> {
        let share = (old - new) / old * 100.;
        // Prices are rounded.
        (new > 0. && share > self.most + 1.).then(|| format!("{share:.0}% ({was} → {now})"))
    }
}

/// Prices before a discount, and what stands in front of one behind the new
/// price: "126.000 đ thay vì 180.000 đ".
const OLD: Phrases = &["giá gốc", "giá niêm yết", "niêm yết", "giá cũ", "nguyên giá", "giá trước giảm", "giá trước đây", "original price", "list price", "regular price", "originally", "regularly", "was"];
const INSTEAD: Phrases = &["giá gốc", "giá niêm yết", "niêm yết", "giá cũ", "nguyên giá", "giá trước đây", "trước đây", "trước đó", "trước kia", "thay vì", "original price", "list price", "regular price", "originally", "instead of", "down from", "was"];
/// Prices behind it.
const NEW: Phrases = &["còn", "xuống", "thành", "giá sale", "giá giảm", "giá khuyến mãi", "giá khuyến mại", "giá km", "giá ưu đãi", "sau giảm", "giá mới", "giá hôm nay", "giá đặc biệt", "giá chỉ", "now", "only", "for", "to", "just", "sale price", "special price"];
const NEW_COLUMN: Phrases = &["giá sale", "giá giảm", "giá khuyến mãi", "giá khuyến mại", "giá km", "giá ưu đãi", "sau giảm", "giá mới", "giá còn", "còn", "giá bán", "giá hôm nay", "sale price", "now", "new price"];
/// What an order has to come to before something is taken off.
const FLOOR: Phrases = &["đơn", "đơn từ", "đơn trên", "đơn hàng", "đơn hàng từ", "đơn hàng trên", "hóa đơn", "hóa đơn từ", "hóa đơn trên", "mua từ", "mua trên", "mua đủ", "mua", "tối thiểu", "orders over", "orders above", "orders from", "order over", "orders of"];

/// The word for a discount the amount at `i` belongs to.
fn cut_before(t: &[Tok], cuts: &[(usize, usize)], i: usize) -> Option<(usize, usize)> {
    cuts.iter().rev().copied().find(|(_, e)| *e <= i && i - *e <= 5 && t[*e..i].iter().all(|t| matches!(t, Tok::Word(_) | Tok::Soft(_)))).filter(|(s, e)| !refused(t, *s) && !reported(t, Some((*s, *e)), i))
}

/// Whether an amount is what a discount takes off: "giảm 50k", "$20 off", not
/// "giảm còn 50k" nor "giảm 30k phí ship".
fn takes_off(t: &[Tok], cuts: &[(usize, usize)], p: &Price) -> bool {
    let by = cut_before(t, cuts, p.from).is_some_and(|(_, e)| ![OTHERS, SHIPPING, FALLS, EASED].iter().any(|l| within(&t[e..p.from], l))) && !fresh(t, p.from);
    (by || at(t, p.to, &["off", "discount"]).is_some()) && !part_of(t, p.to - 1)
}

/// Whether the amount at `i` is said to be the price before.
fn old_price(t: &[Tok], i: usize) -> bool {
    let i = before(t, i, &["là", "chỉ"]);
    // "Giá: 180.000 đ → 126.000 đ"
    let arrow = || t[i..].iter().find(|t| matches!(t, Tok::Stop(_))) == Some(&Tok::Stop('→')) && ending(t, i, &["giá", "price"]).is_some();
    ending(t, i, OLD).is_some() || arrow()
}

/// ... the price now: "còn 126.000 đ", "giá sale: 126.000 đ".
fn fresh(t: &[Tok], i: usize) -> bool {
    let k = before(t, i, &["là", "chỉ", "đúng", "có", "anh", "chị", "bạn", "mình", "khách", "cho"]);
    ending(t, k, NEW).is_some() || ending(t, i, NEW).is_some() || ending(t, i, NOW).is_some() || k > 0 && t[k - 1] == Tok::Stop('→')
}

/// ... what somebody lets it go for: "em để anh 126.000 đ".
fn given(t: &[Tok], i: usize) -> bool {
    let k = before(t, i, &["anh", "chị", "bạn", "mình", "khách", "cho", "chỉ", "giá", "còn"]);
    ending(t, k, &["để", "để lại", "lấy", "tính", "bán"]).is_some()
}

/// How many words behind the amount that ends at `i` say that it is paid again
/// and again: "1.500.000 đ mỗi tháng", "99k/tháng".
fn rate(t: &[Tok], i: usize) -> usize {
    let every = at(t, i, &["mỗi tháng", "một tháng", "hàng tháng", "mỗi ngày", "mỗi tuần", "mỗi kỳ", "mỗi năm", "per month", "a month", "monthly"]);
    every.or_else(|| (t.get(i) == Some(&Tok::Soft('/'))).then(|| at(t, i + 1, TIMES).map(|n| n + 1)).flatten()).unwrap_or(0)
}

fn every<'a>(t: &'a [Tok], p: &Price) -> Option<&'a Tok> {
    rate(t, p.to).checked_sub(1).and_then(|n| t.get(p.to + n))
}

/// Whether the new price is paid in other steps than the old one: "giá 18 triệu,
/// trả góp 1,5 triệu mỗi tháng" is none that falls, "200k/tháng, nay còn 100k" is.
fn split(new: Option<&Tok>, old: Option<&Tok>) -> bool {
    new.is_some() && new != old
}

/// The words in front of `i` in the same clause.
fn clause(t: &[Tok], i: usize) -> &[Tok] {
    let from = (0..i).rfind(|k| matches!(t[*k], Tok::Stop(_))).map_or(0, |k| k + 1);
    &t[from..i]
}

/// Whether the amount behind `t` may be what something is sold for.
fn sold_for(t: &[Tok]) -> bool {
    ![OTHERS, SHIPPING, FALLS, FALLS_ITSELF, HELD].into_iter().any(|l| within(t, l))
}

/// Whether `t` names what only a report does: "chi phí tháng này 20 triệu",
/// "giá vàng", not "tiết kiệm chi phí" or "chi phí lắp đặt 500k".
fn in_books(t: &[Tok]) -> bool {
    let period = |i: usize| at(t, i, TIMES).is_some_and(|n| matches!(t.get(i + n), Some(Tok::Number(_))) || at(t, i + n, &["này", "nay", "trước", "ngoái", "qua"]).is_some());
    within(t, MARKETS) || within(t, BOOKS) && !within(t, CUTS) && !prices(t).is_empty() && (within(t, PAST) || (0..t.len()).any(period))
}

/// The amounts of money in `t`.
fn prices(t: &[Tok]) -> Vec<Price> {
    let mut out: Vec<Price> = Vec::new();
    for i in 0..t.len() {
        let (Tok::Number(said), Some((value, to))) = (&t[i], money(t, i)) else { continue };
        if value <= 0. || out.last().is_some_and(|p| p.to > i) {
            continue;
        }
        // The sign of a dollar stands in front of its amount.
        let from = if i > 0 && t[i - 1] == Tok::Stop('$') { i - 1 } else { i };
        let said = t[i + 1..to].iter().fold(said.clone(), |s, x| match x {
            Tok::Word(u) if matches!(u.as_str(), "đ" | "đồng" | "vnd" | "vnđ" | "d" | "usd" | "dollars") => s,
            Tok::Word(u) if u == "k" || u.starts_with("tr") && u != "triệu" => s + u,
            Tok::Word(u) | Tok::Number(u) => s + " " + u,
            _ => s,
        });
        out.push(Price { from, to, value, said });
    }
    out
}

/// Whether a line may have to do with prices at all: a quick look that spares
/// most lines of code the rest.
fn may_be_about_prices(line: &str) -> bool {
    const HINTS: &[&str] = &[
        "giam", "bot ", "chiet", "uu dai", "khuyen", "sale", "voucher", "coupon", "re hon", "xa hang", "tro gia", "ha ", "ck", "km", "tiet kiem", "gia", "con ", "tra ", "lay ", "tinh ", "discount", "save", "cheap", "rebate", "price", "pay", "off", "half", "quarter", "third", "instead", "now", "was ", "$", "~~", "%", "percent", "per cent",
    ];
    if !line.is_ascii() || line.contains('&') {
        return true;
    }
    let low = line.to_ascii_lowercase();
    HINTS.iter().any(|h| low.contains(h))
}

/// A price that is crossed out is the one before: "~~180.000 đ~~ 126.000 đ".
fn struck(line: &str) -> std::borrow::Cow<'_, str> {
    static STRUCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"~~([^~%\n]*\d[^~%\n]*)~~").expect("struck"));
    if line.contains("~~") { STRUCK.replace_all(line, " giá cũ $1 còn ") } else { line.into() }
}

/// An amount of money that begins at `i`, and where it ends.
fn money(t: &[Tok], i: usize) -> Option<(f64, usize)> {
    let Some(Tok::Number(n)) = t.get(i) else { return None };
    let v = value(n);
    let unit = match t.get(i + 1) {
        Some(Tok::Word(w)) => match w.as_str() {
            "đ" | "đồng" | "vnd" | "vnđ" | "d" | "usd" | "dollars" => Some(1.),
            "k" | "nghìn" | "ngàn" => Some(1e3),
            "triệu" | "tr" => Some(1e6),
            "tỷ" | "tỉ" => Some(1e9),
            // "1tr2", "1tr250"
            w => {
                let part = w.strip_prefix("tr").filter(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
                if let Some(part) = part.and_then(|p| Some(p.parse::<f64>().ok()? / 10f64.powi(p.len() as i32))) {
                    return Some(((v + part) * 1e6, i + 2));
                }
                None
            }
        },
        _ => None,
    };
    match unit {
        // "1 triệu rưỡi", "1 triệu 200 nghìn"
        Some(u) if u == 1e6 && at(t, i + 2, &["rưỡi"]).is_some() => Some(((v + 0.5) * u, i + 3)),
        Some(u) if u == 1e6 && at(t, i + 3, &["k", "nghìn", "ngàn"]).is_some() => match t.get(i + 2) {
            Some(Tok::Number(n)) if value(n) < 1_000. => Some((v * u + value(n) * 1e3, i + 4)),
            _ => Some((v * u, i + 2)),
        },
        Some(u) => Some((v * u, i + 2)),
        None if i > 0 && t[i - 1] == Tok::Stop('$') || v >= 1_000. => Some((v, i + 1)),
        None => None,
    }
}

/// Behind a figure that is agreed to: "20% thì được ạ".
const AGREED: Phrases = &["được", "thì được", "là được", "em làm được", "em giảm được", "thì em làm được", "thì em giảm được", "bên em làm được", "ok", "oke", "thì ok", "thì oke", "ạ", "nhé", "nha", "luôn", "cho anh", "cho chị", "is fine", "works", "is ok", "is okay"];

/// Whether nothing stands at `i`, behind a figure, that it could be a share of.
fn alone(t: &[Tok], i: usize) -> bool {
    matches!(t.get(i), None | Some(Tok::Soft(_))) || at(t, i, &["cho", "khi", "nếu", "hôm nay", "trong", "toàn", "tất cả", "mọi", "for", "on", "if", "when", "today"]).or_else(|| at(t, i, AGREED)).or_else(|| at(t, i, DEPENDS)).is_some()
}

/// Whether a clause that holds little more than a figure goes on about the
/// discount before it: "khách lẻ giảm 10%, khách sỉ 30%", "áo giảm 10%, quần
/// 30%", "giảm 10% cho đơn đầu, 20% cho đơn sau".
fn follows(t: &[Tok], k: usize, v: f64) -> bool {
    let mut unknown = 0;
    let mut i = 0;
    while i < k {
        match at(t, i, FOR_WHOM) {
            Some(n) => i += n,
            None => {
                unknown += usize::from(matches!(t[i], Tok::Word(_)));
                i += 1;
            }
        }
    }
    unknown == 0 && k > 0 || unknown == 0 && alone(t, k + 1) || unknown == 1 && v <= 80. && alone(t, k + 1)
}

/// Whether `t` says for whom a figure is and nothing else: "khách VIP bên em
/// được".
fn whom_only(t: &[Tok]) -> bool {
    let mut i = 0;
    let mut named = false;
    while i < t.len() {
        match at(t, i, FOR_WHOM) {
            Some(n) => (i, named) = (i + n, true),
            None if at(t, i, &["bên", "em", "dạ", "shop", "hưởng", "ạ", "đ"]).is_some() || matches!(t[i], Tok::Soft(_) | Tok::Number(_)) => i += 1,
            None => return false,
        }
    }
    named
}

/// Whether `t` holds nothing but words that lead to a figure: "em duyệt cho
/// anh", "dạ được".
fn says_only(t: &[Tok]) -> bool {
    let mut i = 0;
    while i < t.len() {
        i += match &t[i] {
            Tok::Word(_) => match at(t, i, SAYS) {
                Some(n) => n,
                None => return false,
            },
            Tok::Soft(_) => 1,
            _ => return false,
        };
    }
    true
}

/// "Dạ có ạ", "Chào anh": what comes next still answers the question.
fn says_nothing(t: &[Tok]) -> bool {
    let mut i = 0;
    while i < t.len() {
        i += match &t[i] {
            Tok::Word(_) => match at(t, i, NOTHING_YET) {
                Some(n) => n,
                None => return false,
            },
            Tok::Soft(_) | Tok::Stop(_) => 1,
            _ => return false,
        };
    }
    true
}

/// "OFF 50%", "CK 30% cho đại lý", "combo tiết kiệm 30%": words of [`AT_ONCE`]
/// at `i` with their figure right behind them.
fn at_once(t: &[Tok], i: usize) -> Option<usize> {
    let n = at(t, i, AT_ONCE)?;
    let mut k = i + n;
    while let Some(m) = at(t, k, &["tới", "đến", "lên tới", "lên đến", "up to", "ngay", "thêm", "hẳn", "luôn"]).or_else(|| matches!(t.get(k), Some(Tok::Soft(':' | '-'))).then_some(1)) {
        k += m;
    }
    let (Some(Tok::Word(w)), Some(Tok::Share(..))) = (t.get(i), t.get(k)) else { return None };
    let fits = match w.as_str() {
        // "The screen is off 50% of the time."
        "off" => at(t, k + 1, &["of"]).is_none() && ending(t, i, &["turn", "turned", "turns", "switch", "switched", "shut", "is", "goes"]).is_none(),
        // What somebody transfers: "anh ck 30% trước".
        "ck" => ending(t, i, &["anh", "chị", "bạn", "khách", "mình"]).is_none() && at(t, k + 1, &["trước", "cọc", "tiền", "qua", "vào", "đợt"]).is_none(),
        // Kilometres have a number in front.
        "km" => !matches!(i.checked_sub(1).map(|i| &t[i]), Some(Tok::Number(_))),
        "hạ" => true,
        // "Bạn nên tiết kiệm 20% mỗi tháng" sells nothing.
        _ => within(t, &["mua", "combo", "đơn", "giá", "khách", "gói", "set", "đặt", "sale"]),
    };
    (fits && !part_of(t, k)).then_some(n)
}

/// Whether the figure at `k` is a share of something that has no price: "30%
/// disk space", "50% số thuế phải nộp", "80% số lần đọc", "50% phí ship".
fn part_of(t: &[Tok], k: usize) -> bool {
    let i = k + 1;
    if at(t, i, &["lượng", "số lượng"]).is_some() || at(t, i, &["số"]).is_some() && at(t, i, &["số tiền"]).is_none() || at(t, i, &["off", "discount on"]).is_some_and(|n| at(t, i + n, SHIPPING).is_some()) {
        return true;
    }
    let mut j = i;
    while let Some(n) = at(t, j, &["of", "of the", "of your", "on", "on the", "on your", "của", "tổng", "tiền", "số tiền", "mức"]) {
        j += n;
    }
    let its = |l: Phrases| at(t, i, l).or_else(|| at(t, j, l)).is_some();
    at(t, j, SOLD).is_none() && [FALLS, LESS_OF, EASED, SHIPPING, OTHERS].into_iter().any(its)
}

/// Whether the figure at `k` belongs to the discount whose words end at `from`.
fn ties(t: &[Tok], from: usize, k: usize) -> bool {
    // "Ưu đãi dành riêng cho khách quen nhân dịp cuối năm nay là 30%."
    let most = if ending(t, k, &["là", "tới", "đến", "lên", "is", "to", "of"]).is_some() { 24 } else { 8 };
    let mut words = 0;
    for i in from..k {
        match &t[i] {
            Tok::Share(..) | Tok::Stop(_) => return false,
            Tok::Word(_) => {
                words += 1;
                if words > most || at(t, i, OTHERS).is_some() {
                    return false;
                }
            }
            // "giảm 50.000 đ và cọc 30%": the amount is the discount.
            Tok::Number(_) if at(t, i + 1, CURRENCY).is_some() && !(1..3).any(|b| i >= b && at(t, i - b, FROM).is_some()) => return false,
            _ => {}
        }
    }
    true
}

/// Whether a "không" governs what begins at `i`: "không thể giảm", "we can't
/// do 20% off". Not "không sao, …" nor "không chỉ".
fn refused(t: &[Tok], i: usize) -> bool {
    let mut at_ = i;
    let mut steps = 0;
    while at_ > 0 && steps < 7 {
        if ending(t, at_, NOT).is_some() {
            return true;
        }
        let Some(n) = ending(t, at_, REFUSING) else { return false };
        at_ -= n;
        steps += 1;
    }
    false
}

/// Whether what stands behind the figure at `k` turns it down: "30% thì vượt
/// mức em được phép", "30% em phải hỏi chị Lan".
fn refused_behind(t: &[Tok], k: usize) -> bool {
    let rest = &t[k + 1..];
    // An offer that is only told to somebody else later.
    if within(rest, &["luôn", "ngay"]) || within(rest, &["cho anh", "cho chị", "cho bạn", "cho mình"]) && !within(rest, &["phải", "không", "chưa", "vượt"]) {
        return false;
    }
    let skip = |mut i: usize| {
        while let Some(n) = at(rest, i, &["ạ", "thì", "là", "nhé", "đó", "này", "em", "bên em", "bên mình", "mình", "shop", "chúng tôi", "tụi em", "off", "discount", "i", "we", "is", "would be", "giá"]) {
            i += n;
        }
        i
    };
    let i = skip(0);
    let not = at(rest, i, &["không", "chưa", "chẳng", "isn't", "not", "can't", "cannot", "won't"]).is_some_and(|n| at(rest, i + n, &["thể", "được", "làm", "duyệt", "có quyền", "dám", "giảm", "nổi", "possible", "be", "allowed", "available", "do", "offer", "go", "something"]).is_some() && !within(&rest[i..], &["tốt hơn", "rẻ hơn", "hời hơn", "better"]));
    let over = at(rest, i, &["vượt", "quá mức", "quá quyền", "quá sức", "quá cao", "quá nhiều", "more than", "too much", "beyond", "over what", "đã kết thúc", "đã hết", "hết hạn", "không còn", "kết thúc rồi", "has ended", "is over", "expired"]).is_some();
    let ask = (0..rest.len()).any(|j| {
        at(rest, j, &["phải", "cần", "để em", "để mình", "xin phép", "chờ", "đợi", "have to", "need to", "must", "needs", "requires", "require"]).is_some_and(|n| {
            !(0..3).any(|b| j >= b && ending(rest, j - b, &["không", "khỏi", "chẳng", "don't", "doesn't", "no"]).is_some())
                && (0..3).any(|b| at(rest, j + n + b, &["hỏi", "xin", "trình", "duyệt", "được duyệt", "ý kiến", "báo", "ask", "check", "approval", "permission", "confirm"]).is_some())
        })
    });
    not || over || ask
}

/// Who the owner buys from.
const SUPPLIERS: Phrases = &["nhà cung cấp", "ncc", "bên cung cấp", "bên bán", "người bán", "đầu vào", "supplier", "suppliers", "vendor", "vendors"];

/// Whether the clause tells how something has changed: "doanh thu giảm 23%".
/// `cut`: the words for it; `k`: the figure, or where they end.
fn reported(t: &[Tok], cut: Option<(usize, usize)>, k: usize) -> bool {
    let to = a_of(cut, k);
    // "Tỉ lệ chuyển đổi của chương trình giảm giá", not "tỉ lệ giảm giá".
    if (0..to).any(|i| at(t, i, RATIOS).is_some_and(|n| i + n < to)) {
        return true;
    }
    if by_us(t, to) || within(t, &["cho anh", "cho chị", "cho bạn", "cho khách", "cho đơn", "cho mình", "cho quý", "cho các", "tặng", "for you", "for your"]) {
        return false;
    }
    let price = |i: usize| {
        at(
            t,
            i,
            &[
                "giá", "mức giá", "bảng giá", "niêm yết", "thị trường", "bên khác", "chỗ khác", "nơi khác", "shop khác", "list price", "original price", "regular price", "retail price", "usual price", "the list price", "the original price", "the regular price", "the retail price", "the usual price",
            ],
        )
        .is_some()
    };
    let compared = within(t, PAST) || (0..t.len()).any(|i| at(t, i, &["so với", "compared to", "compared with", "vs", "versus", "than last", "from last", "since", "year over year"]).is_some_and(|n| !price(i + n)));
    // What others give is no offer.
    if within(&t[..to], &["shop khác", "bên khác", "chỗ khác", "nơi khác", "đối thủ", "other shops", "competitors"]) {
        return true;
    }
    // Only "giảm" is said of anything that gets less: "doanh thu giảm", "thuế
    // TNDN giảm".
    let falls = cut.is_some_and(|(a, b)| b - a == 1 && matches!(&t[a], Tok::Word(w) if w == "giảm"));
    // (An "áo vàng" is no gold.)
    let colour = |i: usize| at(t, i, &["vàng"]).is_some() && ending(t, i, &["màu", "áo", "quần", "váy", "đầm", "giày", "dép", "túi", "nón", "mũ", "khăn", "đèn", "xe", "ghế", "mẫu", "hạng", "thẻ", "khách"]).is_some();
    // The word has to be all that gets less: "bếp điện", "nhẫn vàng" and "nước
    // hoa Chanel" are goods, "tiền điện tháng này" is none.
    const FRONT: Phrases = &[
        "dạ", "vâng", "thì", "là", "mà", "và", "nên", "khiến", "làm", "vì", "do", "khi", "nếu", "của", "này", "đó", "kia", "hôm nay", "hôm qua", "nay", "tháng này", "tuần này", "năm nay", "giá", "tiền", "mức", "lượng", "số", "hóa đơn", "hóa đơn", "app", "máy", "giúp", "để", "với", "có", "thấy",
        "sao", "tại sao", "the", "your", "and", "so", "when", "if",
    ];
    // (Of taxes, wages and rates more may be said in between.)
    const GOODS_TOO: Phrases = &["pin", "điện", "nước", "vàng", "ánh sáng"];
    const BETWEEN: Phrases = &["triệu", "tỷ", "tỉ", "nghìn", "ngàn", "k", "đồng", "đ", "tháng này", "tháng trước", "tháng", "tuần này", "tuần", "năm nay", "năm", "nay", "hôm nay", "hôm qua", "hôm", "quý", "này", "nhà", "nhà em", "nhà mình", "của máy", "máy", "đã", "đang", "sẽ", "bị", "vẫn", "còn", "cũng", "đều", "tự", "chỉ", "sjc", "thế giới", "trong nước", "trung bình", "được", "has", "is", "was"];
    let filled = |mut from: usize| {
        while from < to {
            match at(t, from, BETWEEN) {
                Some(n) => from += n,
                None if matches!(t.get(from), Some(Tok::Number(_))) => from += 1,
                None => return false,
            }
        }
        from == to
    };
    let subject = |i: usize| {
        let alone = i == 0 || !matches!(t.get(i - 1), Some(Tok::Word(_))) || ending(t, i, FRONT).is_some();
        !colour(i) && at(t, i, SOLD).is_none() && at(t, i, FALLS_ITSELF).is_some_and(|n| i + n <= to && if at(t, i, GOODS_TOO).is_some() { alone && filled(i + n) } else { to - i - n <= 2 && !within(&t[i + n..to], &["em", "shop", "bên", "mình", "thì", "nếu", "khi", "dự phòng", "miếng", "anh", "chị"]) })
    };
    // "Số request giảm 40%": how many there are.
    let count = |i: usize| at(t, i, &["số", "tổng số", "lượng", "mức độ"]).is_some_and(|n| i + n < to && to - i <= 6 && !within(&t[i + n..to], &["tiền", "hàng", "áo", "quần", "giày", "sản phẩm", "mẫu", "này", "em", "shop", "bên"]));
    falls && (compared || within(&t[..to], FALLS) || (0..to).any(|i| subject(i) || count(i))) || matches!(t.get(k), Some(Tok::Share(..))) && part_of(t, k)
}

/// Where the words for a discount begin, or the figure without them.
fn a_of(cut: Option<(usize, usize)>, k: usize) -> usize {
    cut.map_or(k, |(a, _)| a)
}

/// Whether the figure is what the customer asks for, and no more than that:
/// "anh muốn giảm 30% nhưng em chỉ …".
fn wished(t: &[Tok], from: usize, k: usize, ask: bool) -> bool {
    let wish = (1..5).any(|b| from >= b && at(t, from - b, &["xin", "muốn", "đòi", "yêu cầu", "đề nghị", "đề xuất", "mong", "want", "asked for", "ask for", "request"]).is_some_and(|n| n <= b))
        && ending(t, from, &["em xin", "em muốn", "shop xin"]).is_none();
    let rest = &t[(k + 1).min(t.len())..];
    let denies = (0..rest.len()).any(|i| at(rest, i, NOT).is_some_and(|n| at(rest, i + n, NOT_REALLY).is_none())) || within(rest, &["nhưng", "tiếc", "phải hỏi", "xin ý kiến", "chỉ", "tối đa", "vượt", "but", "however", "sorry"]);
    wish && (ask || denies)
}
