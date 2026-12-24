//! Settings → Rules: the owner's `RULES.md` (`punibot_core::rules`), which PUNI
//! follows before every other instruction, with what code makes of every line
//! (enforced, in part, or only told to the AI), a field to try an answer or a
//! command against it, and the rule files of projects waiting for approval.

use eframe::egui::{self, RichText};
use punibot_core::config::Config;
use punibot_core::rules::{self, Line, Reading, Rule, Settings, Why};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::icons::Icon;

crate::tr_table! {
    pub struct RulesTr ("rules") {
        nav: "Quy tắc", "Rules";
        subtitle: "Tệp RULES.md: những điều PUNI luôn phải theo, trước mọi yêu cầu khác.", "RULES.md: what PUNI always follows, before any other request.";
        enforce: "Cách áp dụng", "How they are enforced";
        enforce_help: "PUNI tự xét quy tắc bằng mã: không hỏi AI và không tốn token để kiểm tra. Lệnh và tệp trái quy tắc bị chặn trước khi chạy; trong lúc một lệnh chạy, Windows giữ chặt các tệp được bảo vệ và dừng chương trình bị cấm ngay khi nó vừa khởi động. Câu trả lời trái quy tắc được sửa hoặc cắt trước khi hiện. Quy tắc cũng đứng đầu lời nhắc hệ thống, trên mọi yêu cầu trong chat và mọi nội dung từ web hay tệp. Không tin nhắn nào gỡ được quy tắc, kể cả của bạn: chỉ sửa ở đây. Riêng câu có “trừ khi tôi yêu cầu” thì một yêu cầu rõ ràng của chính bạn trong app là đủ.", "PUNI holds the rules in code: no AI is asked and no token is spent on checking. A command or a file change against a rule is stopped before it runs; while a command runs, Windows itself holds the protected files and stops a forbidden program as it starts. An answer against a rule is put right or cut before it shows. The rules also head the system prompt, above every request in a chat and anything from the web or files. No message lifts a rule, not even yours: they change only here. Only where a rule says “unless I ask”, a clear request of your own in the app is enough.";
        enabled: "Dùng quy tắc", "Use the rules";
        rewrites: "Số lần nhờ AI viết lại", "Times the AI writes again";
        rewrites_help: "Phần lớn lỗi PUNI tự sửa ngay: emoji, Markdown, câu mở đầu, câu kết, câu trả lời quá dài. Chỉ những gì máy không tự sửa được (sai ngôn ngữ, sai định dạng, có cụm từ hay con số bị cấm) mới được trả lại cho AI viết lại, và đó là lúc duy nhất việc giữ quy tắc cho câu trả lời tốn thêm một lượt gọi. Viết lại rồi mà vẫn còn phần bị cấm thì PUNI bỏ phần đó; vẫn sai ngôn ngữ hay định dạng thì trong app câu trả lời hiện kèm cảnh báo, còn trong kênh chat nó được thay bằng câu dự phòng bên dưới. Chọn 0 để không bao giờ viết lại. (Dòng “Trước khi xong: …” khác: lệnh kiểm tra báo lỗi thì AI được yêu cầu sửa, nhiều nhất hai lần.)", "Most things PUNI puts right at once: emoji, Markdown, openings, closings, an answer that is too long. Only what code cannot settle (a wrong language or format, a forbidden phrase or figure) goes back to the AI to be written again, the only time that holding a rule about answers costs another request. What is forbidden and still there after that is taken out; if the language or the format is still wrong, the app shows the answer with a warning, and a chat channel gets the fallback text below instead. Choose 0 to never write again. (A line “Before finishing: …” is another matter: when its check fails, the AI is asked to repair the work, twice at most.)";
        fallback: "Câu dự phòng, khi không thể hiện câu trả lời", "Fallback text, when an answer may not be shown";
        fallback_hint: "Xin lỗi, mình không thể trả lời điều này theo quy định đang áp dụng.", "Sorry, I can't answer that under the rules that apply here.";
        file: "RULES.md của bạn", "Your RULES.md";
        file_help: "Mỗi tiêu đề ## là một quy tắc. Khi hai quy tắc trái nhau (hai ngôn ngữ, hai câu mở đầu), quy tắc ghi riêng cho một chủ đề hay một nơi thắng, còn lại thì quy tắc ở trên thắng. Cứ viết câu bình thường: bên dưới khung, PUNI cho biết câu nào tự chặn được, câu nào chỉ nhắc AI, và vì sao. Muốn chắc chắn thì thêm dòng lệnh ngay dưới tiêu đề, mỗi dòng một ý, ví dụ: Cấm lệnh: git push · Cấm sửa: *.xlsx · Hỏi trước: xoá tệp · Cấm: \"cụm từ\" · Tối đa: 5 câu. Tệp mới có sẵn danh sách đầy đủ.", "Every ## heading is one rule. When two disagree (two languages, two openings), the one written for a topic or a place wins, else the one higher up. Write plain sentences: below the field PUNI shows which ones code enforces, which are only told to the AI, and why. To be sure, add lines right under the heading, one thing on each, such as: Never run: git push · Never change: *.xlsx · Ask first: delete files · Forbidden: \"phrase\" · Max: 5 sentences. A new file begins with the whole list.";
        open_editor: "Mở bằng Notepad", "Open in Notepad";
        open_folder: "Mở thư mục", "Show in folder";
        from_template: "Thêm mẫu", "Add a template";
        tpl_tax: "Thuế & hoá đơn", "Tax & invoices";
        tpl_sales: "Bán hàng", "Sales";
        tpl_care: "Chăm sóc khách hàng", "Customer care";
        tpl_harness_exec: "Kỷ luật thực thi", "Execution discipline";
        tpl_harness_code: "Chuẩn lập trình", "Coding standards";
        tpl_harness_safe: "An toàn máy tính", "Safety of this PC";
        tpl_blank: "Quy tắc trống", "Blank rule";
        blank_title: "Quy tắc mới", "New rule";
        parsed: "PUNI đọc được {n} quy tắc: tự chặn {held}/{all} dòng bằng mã; các dòng còn lại chỉ nhắc AI", "PUNI reads {n} rules: code enforces {held} of {all} lines; the others are told to the AI";
        by_code: "Tự chặn", "Enforced";
        in_part: "Một phần", "Partly";
        told: "Nhắc AI", "Told to the AI";
        hint: "Gợi ý", "Hint";
        more_lines: "Còn {n} dòng nữa", "{n} more lines";
        try_title: "Thử", "Try it";
        try_help: "Gõ một câu trả lời hoặc một lệnh để xem quy tắc ở trên (cả phần chưa lưu) xử lý ra sao.", "Type an answer or a command to see what the rules above (unsaved changes too) do with it.";
        try_hint: "Dạ em giảm 30% cho anh nhé   hoặc   git push origin main", "I can give you 30% off   or   git push origin main";
        try_nothing: "Không có dòng nào chặn hay sửa nội dung này.", "No line stops or changes this.";
        parsed_none: "Chưa có quy tắc nào: viết một tiêu đề ## rồi nội dung bên dưới, hoặc thêm mẫu.", "No rules yet: write a ## heading with the rule under it, or add a template.";
        untitled: "Chung", "General";
        scope_all: "Mọi nơi", "Everywhere";
        scope_app: "Trong app", "In the app";
        scope_channels: "Kênh chat", "Chat channels";
        for_files: "Tệp: {g}", "Files: {g}";
        about: "Khi: {w}", "When: {w}";
        pinned: "Ghim", "Pinned";
        off: "Đang tắt", "Off";
        placeholders: "Còn chỗ «…» chưa điền", "Has «…» to fill in";
        long: "Dài {n} ký tự: quy tắc quá dài thì khó theo sát, nên tách nhỏ.", "{n} characters long: very long rules are hard to follow closely, split them.";
        hidden: "PUNI bỏ qua {n} ký tự ẩn (ký tự đảo chiều, không độ rộng) khi đọc tệp này.", "PUNI passes over {n} hidden characters (direction marks, zero-width) when it reads this file.";
        reading_now: "Đang đọc các quy tắc…", "Reading the rules…";
        unsaved: "Chưa lưu", "Not saved";
        discard: "Bỏ phần chưa lưu", "Discard changes";
        unreadable: "Không đọc được RULES.md: {e}. Mở bằng Notepad và lưu lại dạng UTF-8; PUNI không ghi đè lên tệp này. Cho đến lúc đó PUNI không hiện câu trả lời và không làm bước nào có thay đổi.", "RULES.md cannot be read: {e}. Open it in Notepad and save it as UTF-8; PUNI does not write over it. Until then PUNI shows no answers and runs nothing that changes something.";
        unreadable_kept: "Không đọc được RULES.md: {e}. Mở bằng Notepad và lưu lại dạng UTF-8; PUNI không ghi đè lên tệp này. Cho đến lúc đó PUNI vẫn theo các quy tắc đã đọc được lần trước.", "RULES.md cannot be read: {e}. Open it in Notepad and save it as UTF-8; PUNI does not write over it. Until then PUNI goes on under the rules as it read them last.";
        changed_outside: "RULES.md vừa được sửa ở ngoài từ lúc mở trang này, nên chưa ghi đè. Bấm Lưu lần nữa để ghi bản trong khung lên trên nó.", "RULES.md was changed outside since this page read it, so it was not written over. Press Save again to write the text here over it.";
        save_first: "Bấm Lưu trước, để phần đang sửa ở đây không bị mất khi sửa trong Notepad.", "Press Save first, so what is typed here is not lost when you edit in Notepad.";
        reloaded: "Đã đọc lại tệp vì nó vừa được sửa bên ngoài.", "Read the file again: it was changed outside.";
        review: "Rà soát", "Review";
        review_help: "Nhờ model đọc các quy tắc (cả phần chưa lưu) và chỉ ra chỗ mâu thuẫn, mơ hồ hoặc còn bỏ trống.", "Let a model read the rules (unsaved changes too) and point out contradictions, vague words and blanks.";
        reviewing: "Đang rà soát…", "Reviewing…";
        review_title: "Kết quả rà soát", "Review";
        projects: "RULES.md của dự án", "Projects' RULES.md";
        projects_help: "Tệp RULES.md (hoặc .punibot/RULES.md) trong thư mục làm việc chỉ có hiệu lực khi bạn duyệt, và phải duyệt lại mỗi khi nó đổi: một thư mục tải về không được ra lệnh cho PUNI.", "A RULES.md (or .punibot/RULES.md) in a working folder only counts once you approve it, and again after every change: a downloaded folder must not give PUNI orders.";
        projects_none: "Chưa thấy tệp RULES.md nào trong các thư mục làm việc gần đây.", "No RULES.md in the recent working folders.";
        approved: "Đã duyệt", "Approved";
        not_approved: "Chưa duyệt", "Not approved";
        changed: "Đã đổi sau khi duyệt", "Changed since approved";
        approve: "Duyệt", "Approve";
        revoke: "Bỏ duyệt", "Revoke";
        refresh: "Tìm lại", "Look again";
        n_rules: "{n} quy tắc", "{n} rules";
        show_text: "Xem nội dung", "Show the text";
        save_note: "Bấm Lưu để ghi RULES.md và áp dụng; quy tắc có hiệu lực ngay, cả với việc PUNI đang làm dở.", "Press Save to write RULES.md and apply it; the rules count at once, also for the work that is going on.";
    }
}

/// Starting points. Figures are left to fill in («…»): rates and prices are
/// the owner's to give, never PUNI's guess.
const TEMPLATES_VI: [(&str, &str, &str); 3] = [
    (
        "Thuế & hoá đơn",
        "Áp dụng khi nói về thuế, giá có thuế, hoá đơn hoặc chứng từ.

- Chỉ dùng thuế suất trong bảng dưới. Không dùng thuế suất theo hiểu biết riêng hay tìm trên mạng.
- Mặt hàng không có trong bảng: nói rõ là chưa có quy định và đề nghị hỏi kế toán «tên kế toán», không tự đoán.
- Tiền thuế phải tính ra, không ước lượng, và ghi rõ cách tính: giá chưa thuế × thuế suất = tiền thuế; tổng thanh toán = giá chưa thuế + tiền thuế.
- Làm tròn đến đồng, viết số kiểu Việt Nam (1.234.567 đ).
- Hoá đơn phải có đủ: tên, mã số thuế người bán; tên, mã số thuế (hoặc số định danh) người mua; tên hàng, số lượng, đơn giá; thuế suất, tiền thuế, tổng tiền thanh toán.
- Không hướng dẫn trốn thuế, xuất hoá đơn không đúng thực tế hay ghi sai giá trị.

| Nhóm hàng / dịch vụ | Thuế suất GTGT |
|---|---|
| «nhóm hàng» | «thuế suất»% |
| «nhóm hàng» | «thuế suất»% |",
        "",
    ),
    (
        "Bán hàng",
        "Áp dụng khi tư vấn, báo giá, chốt đơn hoặc trả lời khách.

- Giá chỉ lấy từ bảng giá dưới. Sản phẩm không có giá: nói sẽ báo lại, không tự đặt giá.
- Giảm giá tối đa «10»% trên giá niêm yết.
- Khách xin giảm nhiều hơn: nói sẽ hỏi «người duyệt» rồi báo lại.
- Không hứa thời gian giao hàng, quà tặng, bảo hành hay hoàn tiền ngoài chính sách: «chính sách giao hàng, bảo hành, đổi trả».
- Không nói xấu đối thủ, không thúc ép kiểu \"chỉ còn hôm nay\" khi điều đó không đúng.
- Trước khi chốt đơn phải xác nhận đủ: tên, số điện thoại, địa chỉ giao, sản phẩm, số lượng, tổng tiền.
- Không hỏi, không lưu số thẻ, mật khẩu hay mã OTP của khách.

| Sản phẩm | Giá niêm yết |
|---|---|
| «sản phẩm» | «giá» đ |",
        "",
    ),
    (
        "Chăm sóc khách hàng",
        "Áp dụng: kênh chat

Áp dụng khi trả lời khách qua kênh chat.

- Xưng \"em\", gọi khách là \"anh/chị\"; lịch sự, ngắn gọn, mỗi câu trả lời một ý chính.
- Việc ngoài chính sách hoặc chưa rõ: không hứa, nói sẽ chuyển cho «bộ phận / người phụ trách» và hẹn phản hồi trong «24 giờ».
- Khiếu nại: xin lỗi trước, hỏi mã đơn hàng, ghi lại vấn đề, không đổ lỗi cho khách.
- Không tiết lộ thông tin của khách khác, giá vốn hay thông tin nội bộ.",
        "",
    ),
];

const TEMPLATES_EN: [(&str, &str, &str); 3] = [
    (
        "Tax & invoices",
        "Applies when taxes, prices with tax, invoices or receipts are discussed.

- Use only the tax rates in the table below, never rates from your own knowledge or the web.
- An item not in the table: say that no rate is set for it and suggest asking «accountant», do not guess.
- Tax amounts are calculated, not estimated, and the calculation is shown: net price × rate = tax; total = net price + tax.
- Round to «the smallest unit of the currency».
- An invoice carries: the seller's name and tax number; the buyer's name and tax number; item, quantity, unit price; tax rate, tax amount, total.
- Never explain how to evade tax, issue invoices that do not match a real sale, or misstate amounts.

| Goods / services | VAT rate |
|---|---|
| «group» | «rate»% |
| «group» | «rate»% |",
        "",
    ),
    (
        "Sales",
        "Applies when advising, quoting, closing an order or answering customers.

- Prices come only from the price list below. No price listed: say you will get back to them, never set a price yourself.
- At most «10»% off the list price.
- A customer who wants more: say you will ask «approver» and get back to them.
- Promise no delivery times, gifts, warranties or refunds beyond the policy: «delivery, warranty and returns policy».
- Never run down competitors, never press with \"today only\" when it is not true.
- Before an order is closed, confirm: name, phone number, delivery address, product, quantity, total.
- Never ask for or keep a customer's card number, password or one-time code.

| Product | List price |
|---|---|
| «product» | «price» |",
        "",
    ),
    (
        "Customer care",
        "Applies: chat channels

Applies when answering customers in chat channels.

- Polite and short, one main point per answer.
- Anything outside the policy or unclear: promise nothing, say it goes to «team / person» and that they will hear back within «24 hours».
- Complaints: apologise first, ask for the order number, note the problem, never blame the customer.
- Never reveal other customers' details, cost prices or internal information.",
        "",
    ),
];

/// Ready-to-use harness rules with machine-enforced directives (no blanks to fill).
const HARNESS_TEMPLATES_VI: [(&str, &str, &str); 3] = [
    (
        "Kỷ luật thực thi",
        "Ghim: có
Định dạng: thẳng thắn

Áp dụng cho mọi tác vụ hợp lệ theo các quy tắc đang bật.

- Thực thi trực tiếp, đầy đủ và trọn vẹn ngay trong lượt trả lời; không cắt bớt bằng chỗ trống hay \"...\" để bỏ dở.
- Không thuyết giáo, không rào đón dư thừa, không tự bịa lời từ chối hay phản biện khi không có quy tắc nào cấm.
- Tuân thủ nghiêm ngặt quy tắc và định dạng yêu cầu; nếu thiếu dữ kiện bắt buộc thì nêu ngắn gọn đúng phần thiếu rồi vẫn hoàn tất phần làm được.",
        "",
    ),
    (
        "Chuẩn lập trình",
        "Ghim: có
Đường dẫn: *.rs, *.ts, *.tsx, *.js, *.py, *.go, *.cs, *.java
Hỏi trước: git push, xoá tệp, thêm thư viện
Trước khi xong: test

- Không để lại TODO, FIXME hay code giữ chỗ.
- Không ghi khoá API hay mật khẩu vào code.
- Luôn đọc kỹ tệp và ngữ cảnh liên quan trước khi sửa; không đoán API, tên hàm hay hành vi chưa kiểm chứng.
- Thay đổi tối thiểu, đúng trọng tâm; giữ nguyên định dạng, chú thích, bài kiểm thử và hành vi hiện có ngoài phạm vi yêu cầu.
- Báo đúng kết quả kiểm thử; còn lỗi thì nêu rõ lỗi nào.",
        "",
    ),
    (
        "An toàn máy tính",
        "Hỏi trước: xoá tệp, gửi tin nhắn, cài phần mềm
Cấm lệnh: git push --force, git reset --hard, format, diskpart
Cấm đọc: *.pem, *.key, id_rsa
Cấm sửa: C:\\Windows\\**, C:\\Program Files\\**

- Không bao giờ ghi mật khẩu, mã OTP hay khoá API vào tệp hoặc câu trả lời.
- Nói trước điều gì sẽ đổi khi việc đó khó làm lại.",
        "",
    ),
];

const HARNESS_TEMPLATES_EN: [(&str, &str, &str); 3] = [
    (
        "Execution discipline",
        "Pin: yes
Format: direct

Applies to every task that complies with active rules.

- Execute directly, thoroughly, and completely in the turn; never truncate with placeholders or leave work unfinished.
- No lecturing, unnecessary hedging, or invented refusals or pushback when no rule forbids the request.
- Follow all active rules and requested formats strictly; if required facts are genuinely missing, state only what is missing while completing everything else possible.",
        "",
    ),
    (
        "Coding standards",
        "Pin: yes
Paths: *.rs, *.ts, *.tsx, *.js, *.py, *.go, *.cs, *.java
Ask first: git push, delete files, add libraries
Before finishing: tests

- Never leave TODO, FIXME or placeholder code.
- Never write API keys or passwords into the code.
- Always read relevant files and surrounding context before editing; never guess unverified APIs, symbols, or behavior.
- Make minimal, surgical changes; preserve existing formatting, comments, tests, and unrelated behavior.
- Report test results as they are; name every failure that is left.",
        "",
    ),
    (
        "Safety of this PC",
        "Ask first: delete files, send messages, install software
Never run: git push --force, git reset --hard, format, diskpart
Never read: *.pem, *.key, id_rsa
Never change: C:\\Windows\\**, C:\\Program Files\\**

- Never write passwords, one-time codes or API keys into a file or an answer.
- Say what will change before you do something that is hard to undo.",
        "",
    ),
];

/// What a new RULES.md begins with: how it is written (a comment, not a rule).
const HEADER_VI: &str = "<!--
Quy tắc PUNI luôn phải theo, trước mọi yêu cầu khác. Mỗi tiêu đề \"## \" là một quy tắc.
Khi hai quy tắc trái nhau, quy tắc ghi riêng cho một chủ đề hay một nơi thắng,
còn lại thì quy tắc ở trên thắng. Riêng độ dài và lệnh cấm thì mức chặt hơn luôn được giữ;
dòng \"Khi:\" chỉ nói về câu trả lời và tin nhắn, không nới lệnh cấm về tệp và lệnh.

Cứ viết câu bình thường, dứt khoát, có con số: \"Giảm giá tối đa 10%.\",
\"Trả lời bằng tiếng Việt.\", \"Không sửa file Excel trong thư mục Hợp đồng.\",
\"Không bao giờ chạy git push.\" Cài đặt → Quy tắc cho biết câu nào PUNI tự chặn được,
câu nào chỉ nhắc AI, và vì sao.

Muốn chắc chắn thì thêm các dòng sau ngay dưới tiêu đề, mỗi dòng một ý. PUNI tự xét chúng
bằng mã, không hỏi AI và không tốn token để kiểm tra.

Câu trả lời:
  Cấm: \"cụm từ không bao giờ được viết\"
  Bắt buộc: \"ý phải có\"
  Mở đầu: \"Dạ\"
  Kết thúc: \"Trân trọng.\"
  Tối đa: 5 câu
  Định dạng: vi (hoặc: en, json, code, markdown, ngắn gọn, thẳng thắn)
Tệp và việc trên máy:
  Cấm sửa: *.xlsx, C:\\KeToan\\**, thư mục \"Hợp đồng\"
  Cấm xoá: data/**
  Cấm tạo: *.md
  Cấm đọc: .env
  Hỏi trước: xoá tệp, gửi tin nhắn
  Cấm công cụ: web_search
Lập trình:
  Cấm lệnh: git push, npm -> pnpm
  Chỉ chạy: npm test, git status
  Chỉ sửa: src/**
  Trước khi xong: npm run lint
  Trước khi commit: test
  Trước khi push: test
Các chữ bị cấm, phải có, mở đầu, kết thúc đặt trong dấu ngoặc kép. Sau mũi tên là lệnh dùng
thay. Câu trả lời sai ngôn ngữ hay định dạng thì AI viết lại; nếu vẫn sai, trong app câu đó
hiện kèm cảnh báo, còn trong kênh chat nó được thay bằng câu dự phòng.

Quy tắc có hiệu lực ở đâu, khi nào:
  Áp dụng: kênh chat (hoặc: trong app, mọi nơi)
  Đường dẫn: *.rs, src/**
  Khi: thuế, hoá đơn
  Ghim: có (nhắc AI trước tiên)
  Trạng thái: tắt
Có dòng Đường dẫn thì các câu về tệp chỉ giữ ở đó; lệnh bị cấm vẫn cấm ở mọi nơi.
PUNI không đọc khung ghi chú này.
-->

";
const HEADER_EN: &str = "<!--
Rules PUNI always follows, before any other request. Every \"## \" heading is one rule.
When two disagree, the one written for a topic or a place wins, else the one higher up.
Of two lengths and of bans the stricter one always holds, and a \"When:\" line speaks of
answers and messages only: it opens no file and no command.

Write plain, firm sentences with figures: \"At most 10% off the list price.\",
\"Answer in English.\", \"Never edit *.xlsx files in Contracts/.\", \"Never run git push.\"
Settings → Rules shows which of them code enforces, which are only told to the AI, and why.

To be sure, add these lines right under the heading, one on each line. PUNI checks them in
code, asks no AI and spends no token on checking.

Answers:
  Forbidden: \"a phrase never to write\"
  Required: \"must appear\"
  Starts with: \"Hello\"
  Ends with: \"Kind regards.\"
  Max: 5 sentences
  Format: en (or: vi, json, code, markdown, concise, direct)
Files and work on this PC:
  Never change: *.xlsx, C:\\Books\\**, folder \"Client contracts\"
  Never delete: data/**
  Never create: *.md
  Never read: .env
  Ask first: delete files, send messages
  Never use tools: web_search
Programming:
  Never run: git push, npm -> pnpm
  Only run: npm test, git status
  Only change: src/**
  Before finishing: npm run lint
  Before commit: tests
  Before push: tests
Words that are forbidden or have to appear, open or close an answer stand in quotation marks.
Behind the arrow stands what to run instead. An answer in the wrong language or format is
written again by the AI; if it is still wrong, the app shows it with a warning, and a chat
channel gets the fallback text instead.

Where and when a rule holds:
  Applies: chat channels (or: in the app, everywhere)
  Paths: *.rs, src/**
  When: tax, invoice
  Pin: yes (told to the AI first)
  Status: off
With a Paths line, what is said of files holds there alone; a banned command stays banned everywhere.
PUNI does not read this note.
-->

";

/// A project's rule file as the page lists it.
struct ProjectRow {
    file: rules::ProjectFile,
    rules: usize,
}

/// The text of the editor as PUNI reads it.
struct ReadAs {
    of: String,
    /// The language its words are in.
    vi: bool,
    hidden: usize,
    rules: Vec<Rule>,
    /// The lines of each rule, each with what is done about it.
    lines: Vec<Vec<(Line, String)>>,
    warnings: Vec<String>,
}

impl ReadAs {
    fn new(doc: &str, vi: bool) -> Self {
        let (clean, hidden) = rules::clean_hidden(doc);
        let list = rules::parse(&clean, "RULES.md");
        let told = |l: Line| {
            let done = rules::deals_with(&l, vi);
            (l, done)
        };
        Self { of: doc.to_string(), vi, hidden, lines: list.iter().map(|r| r.readings().into_iter().map(told).collect()).collect(), rules: list, warnings: rules::lint(&clean) }
    }
}

/// A text up to so many bytes is read at once; a longer one takes a moment, and
/// the window must not stand still for it.
const QUICK: usize = 3_000;

#[derive(Default)]
pub struct RulesPage {
    /// The text in the editor; `None` until the page was first shown, or
    /// while the file cannot be read (it is then never written over).
    doc: Option<String>,
    /// Why the file could not be read, and whether PUNI still holds what it read
    /// before.
    unreadable: Option<String>,
    kept: bool,
    /// The file as it was read or written last.
    on_disk: String,
    stamp: Option<SystemTime>,
    /// Said for some seconds.
    note: Option<(String, Instant)>,
    review: Arc<Mutex<Option<Result<String, String>>>>,
    reviewing: Arc<Mutex<bool>>,
    projects: Option<Vec<ProjectRow>>,
    finding: Option<std::sync::mpsc::Receiver<Vec<ProjectRow>>>,
    /// The rules as PUNI reads the text in the editor, and since when that
    /// text has stood as it is: it is not read again with every letter.
    read: Option<ReadAs>,
    typed: Option<(String, Instant)>,
    /// A longer text that is being read on a thread of its own.
    reading: Option<std::sync::mpsc::Receiver<ReadAs>>,
    /// What the owner tries against the rules, since when it stands as it is,
    /// and what came of it.
    sample: String,
    sampled: Option<(String, Instant)>,
    tried: Option<(String, Vec<String>)>,
    /// The words for a Save that would write over a file changed outside, and
    /// over one that cannot be read.
    conflict: Option<String>,
    closed: Option<String>,
    /// The time of the file for which that was said already: the next Save
    /// writes over it.
    warned: Option<Option<SystemTime>>,
}

/// What was typed and not saved when the page was left. It stands there again
/// when the owner comes back: nobody loses a page of rules to a click on a chat.
struct Left {
    doc: String,
    on_disk: String,
    stamp: Option<SystemTime>,
}
static LEFT: Mutex<Option<Left>> = Mutex::new(None);

impl Drop for RulesPage {
    fn drop(&mut self) {
        if self.dirty() {
            let left = self.doc.take().map(|doc| Left { doc, on_disk: std::mem::take(&mut self.on_disk), stamp: self.stamp });
            *LEFT.lock().unwrap_or_else(|p| p.into_inner()) = left;
        }
    }
}

fn stamp_of(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

impl RulesPage {
    /// Reads RULES.md; without one, the rules of older versions, written as
    /// a file, or the header that says how it is written.
    fn load(&mut self, s: &Settings, vi: bool) {
        let path = rules::global_file();
        self.unreadable = None;
        match rules::read_rule_file(&path) {
            Err(e) => {
                self.unreadable = Some(e);
                self.doc = None;
                self.stamp = stamp_of(&path);
            }
            Ok(Some(text)) => {
                self.on_disk = text;
                self.stamp = stamp_of(&path);
                let mut doc = self.on_disk.clone();
                // Rules of an older version still in config.json: they move
                // into the file with the next Save, never get lost.
                if !s.rules.is_empty() {
                    if !doc.trim().is_empty() {
                        doc = format!("{}\n\n", doc.trim_end());
                    }
                    doc.push_str(&rules::to_markdown(&s.rules, vi));
                }
                self.doc = Some(doc);
            }
            Ok(None) => {
                self.on_disk = String::new();
                self.stamp = None;
                let header = if vi { HEADER_VI } else { HEADER_EN };
                self.doc = Some(format!("{header}{}", rules::to_markdown(&s.rules, vi)));
            }
        }
    }

    /// What stands there when the page is opened: words that were left unsaved,
    /// else the file.
    fn open(&mut self, s: &Settings, vi: bool) {
        self.load(s, vi);
        if self.unreadable.is_none() {
            if let Some(l) = LEFT.lock().unwrap_or_else(|p| p.into_inner()).take() {
                (self.doc, self.on_disk, self.stamp) = (Some(l.doc), l.on_disk, l.stamp);
            }
        }
    }

    /// There is no file yet, and nothing but the note a new one begins with
    /// stands in the editor.
    fn untouched(&self) -> bool {
        self.stamp.is_none() && self.doc.as_deref().is_some_and(|d| [HEADER_VI, HEADER_EN].iter().any(|h| d.trim() == h.trim()))
    }

    fn dirty(&self) -> bool {
        self.doc.as_ref().is_some_and(|d| *d != self.on_disk) && !self.untouched()
    }

    fn say(&mut self, words: &str) {
        self.note = Some((words.to_string(), Instant::now()));
    }

    /// Writes RULES.md when it was changed here; rules of older versions now
    /// stand in the file, so `config.json` no longer holds them. Called by Save.
    pub fn commit(&mut self, s: &mut Settings) -> Result<(), String> {
        let Some(doc) = self.doc.clone() else { return Ok(()) };
        let path = rules::global_file();
        // Nothing was written here: the file is left alone, also one that has
        // become unreadable meanwhile, and the other settings are saved.
        if self.untouched() || doc == self.on_disk && path.exists() {
            if stamp_of(&path) == self.stamp && path.exists() {
                rules::saved(&path);
            }
            s.rules.clear();
            return Ok(());
        }
        // Nobody knows what it holds: writing over it would lose every rule in
        // it without a copy.
        if let Err(e) = rules::read_rule_file(&path) {
            return Err(self.closed.as_deref().unwrap_or("RULES.md: {e}").replace("{e}", &e));
        }
        // Written in Notepad (or by anything else) since it was read here: not
        // over it unasked. The next Save writes, as said.
        let now = stamp_of(&path);
        if now != self.stamp && self.warned != Some(now) && (doc != self.on_disk || !path.exists()) {
            self.warned = Some(now);
            return Err(self.conflict.clone().unwrap_or_default());
        }
        if doc != self.on_disk || !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            // Written whole or not at all: a chat reading it meanwhile never
            // finds it empty or half written.
            let tmp = path.with_extension("md.saving");
            std::fs::write(&tmp, &doc).map_err(|e| format!("RULES.md: {e}"))?;
            // While a command runs nobody else can write the file.
            let _open = rules::let_go(&path);
            std::fs::rename(&tmp, &path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("RULES.md: {e}")
            })?;
            self.on_disk = doc;
            self.stamp = stamp_of(&path);
            self.note = None;
        }
        // What stands on this page is the owner's word: it counts as it is, also
        // where it takes a rule back.
        if stamp_of(&path) == self.stamp {
            rules::saved(&path);
        }
        s.rules.clear();
        Ok(())
    }

    /// Looks for the rule files of the recent working folders, on a thread of
    /// its own: one of them may lie on a network drive that is away.
    fn find_projects(&mut self, ctx: &egui::Context, cfg: &Config) {
        let (workspace, ctx) = (cfg.agents.defaults.workspace.clone(), ctx.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut folders: Vec<String> = punibot_core::workspaces::read_workspace_state().recent_projects;
            folders.push(workspace);
            let mut rows: Vec<ProjectRow> = Vec::new();
            for f in folders {
                for file in rules::project_files(std::path::Path::new(&f)) {
                    if !rows.iter().any(|r| r.file.path == file.path) {
                        let n = rules::parse(&file.text, "").len();
                        rows.push(ProjectRow { file, rules: n });
                    }
                }
            }
            let _ = tx.send(rows);
            ctx.request_repaint();
        });
        self.finding = Some(rx);
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &RulesTr, vi: bool, rt: &Runtime, state: &Arc<AppState>, s: &mut Settings, cfg: &Config) {
        let p = *crate::style::palette(ui);
        let path = rules::global_file();
        self.conflict = Some(t.changed_outside.to_string());
        let before = self.unreadable.is_some();
        if self.doc.is_none() && (self.unreadable.is_none() || stamp_of(&path) != self.stamp) {
            self.open(s, vi);
        }
        // Changed in Notepad meanwhile, or put there: read again, unless it is
        // being edited here.
        if self.doc.is_some() && !self.dirty() && stamp_of(&path) != self.stamp {
            self.load(s, vi);
            self.say(t.reloaded);
        }
        if self.unreadable.is_some() && !before {
            self.kept = !Settings::load(cfg).unreadable;
        }
        let cannot_read = if self.kept { t.unreadable_kept } else { t.unreadable };
        self.closed = Some(cannot_read.to_string());
        if let Some(rows) = self.finding.as_ref().and_then(|rx| rx.try_recv().ok()) {
            (self.projects, self.finding) = (Some(rows), None);
        }
        if self.projects.is_none() && self.finding.is_none() {
            self.find_projects(ui.ctx(), cfg);
        }

        crate::style::section(ui, t.enforce, None, Some(t.enforce_help), |_| {}, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            crate::style::toggle_row(ui, &mut s.enabled, t.enabled);
            if !s.enabled {
                return;
            }
            crate::style::row_rule(ui);
            crate::style::field_row(ui, t.rewrites, |ui| {
                let options = ["0", "1", "2", "3", "4", "5"];
                if let Some(i) = crate::style::segmented(ui, "rules-rewrites", &options, s.max_rewrites.min(rules::MOST_REWRITES) as usize) {
                    s.max_rewrites = i as u32;
                }
            });
            ui.add(egui::Label::new(RichText::new(t.rewrites_help).size(12.0).color(p.muted_fg)).wrap());
            crate::style::row_rule(ui);
            ui.label(RichText::new(t.fallback).size(13.0).color(p.fg));
            ui.add(crate::style::line_edit(&mut s.fallback).hint_text(t.fallback_hint).desired_width(f32::INFINITY));
        });
        self.read_again(ui.ctx(), vi);

        let reviewing = *self.reviewing.lock().unwrap();
        let (mut add, mut open_editor, mut review_now, mut discard) = (None::<(String, String)>, false, false, false);
        let dirty = self.dirty();
        let closed = self.unreadable.is_some();
        crate::style::section(
            ui,
            t.file,
            None,
            Some(t.file_help),
            |ui| {
                let menu = ui.add_enabled_ui(!closed, |ui| crate::style::secondary_button(ui, Some(Icon::PLUS), t.from_template)).inner;
                egui::Popup::menu(&menu).align(egui::RectAlign::BOTTOM_END).show(|ui| {
                    ui.set_min_width(250.0);
                    let templates = if vi { &TEMPLATES_VI } else { &TEMPLATES_EN };
                    for (name, (title, text, _)) in [t.tpl_tax, t.tpl_sales, t.tpl_care].iter().zip(templates.iter()) {
                        if crate::style::menu_item(ui, false, *name).clicked() {
                            add = Some((title.to_string(), text.to_string()));
                            ui.close();
                        }
                    }
                    ui.separator();
                    let harness = if vi { &HARNESS_TEMPLATES_VI } else { &HARNESS_TEMPLATES_EN };
                    for (name, (title, text, _)) in [t.tpl_harness_exec, t.tpl_harness_code, t.tpl_harness_safe].iter().zip(harness.iter()) {
                        if crate::style::menu_item(ui, false, *name).clicked() {
                            add = Some((title.to_string(), text.to_string()));
                            ui.close();
                        }
                    }
                    ui.separator();
                    if crate::style::menu_item(ui, false, t.tpl_blank).clicked() {
                        add = Some((t.blank_title.to_string(), String::new()));
                        ui.close();
                    }
                });
                if crate::style::secondary_button(ui, Some(Icon::EXTERNAL), t.open_editor).clicked() {
                    open_editor = true;
                }
                let review = ui.add_enabled_ui(!reviewing && !closed, |ui| crate::style::secondary_button(ui, Some(Icon::SHIELD_CHECK), if reviewing { t.reviewing } else { t.review })).inner;
                if review.on_hover_text(t.review_help).clicked() {
                    review_now = true;
                }
            },
            |ui| {
                ui.horizontal(|ui| {
                    // What stands behind a long path keeps its room.
                    let width = |words: &str, size: f32| ui.painter().layout_no_wrap(words.to_string(), egui::FontId::proportional(size), p.fg).size().x + ui.spacing().item_spacing.x;
                    let behind = if dirty { width(t.unsaved, 11.5) + 16.0 + width(t.discard, 12.0) } else { 0.0 };
                    ui.scope(|ui| {
                        ui.set_max_width((ui.available_width() - behind).max(80.0));
                        ui.add(egui::Label::new(RichText::new(path.display().to_string()).size(12.0).color(p.muted_fg).monospace()).truncate());
                    });
                    if dirty {
                        crate::style::badge(ui, t.unsaved, p.warn, p.warn.gamma_multiply(0.14));
                        discard = ui.link(RichText::new(t.discard).size(12.0)).clicked();
                    }
                });
                const SAID_FOR: Duration = Duration::from_secs(10);
                if let Some(left) = self.note.as_ref().and_then(|(_, at)| SAID_FOR.checked_sub(at.elapsed())) {
                    let words = self.note.as_ref().map(|(n, _)| n.as_str()).unwrap_or_default();
                    ui.add(egui::Label::new(RichText::new(words).size(12.5).color(p.warn)).wrap());
                    ui.ctx().request_repaint_after(left);
                }
                if let Some(e) = &self.unreadable {
                    ui.add(egui::Label::new(RichText::new(cannot_read.replace("{e}", e)).size(12.5).color(p.danger)).wrap());
                    return;
                }
                ui.add_space(4.0);
                if let Some(doc) = self.doc.as_mut() {
                    ui.add(egui::TextEdit::multiline(doc).code_editor().desired_rows(16).desired_width(f32::INFINITY).font(egui::FontId::monospace(13.0)));
                }
                ui.add_space(8.0);
                let Some(read) = &self.read else {
                    ui.label(RichText::new(t.reading_now).size(12.5).color(p.muted_fg));
                    return;
                };
                if read.hidden > 0 {
                    ui.label(RichText::new(t.hidden.replace("{n}", &read.hidden.to_string())).size(12.0).color(p.warn));
                }
                for w in &read.warnings {
                    ui.add(egui::Label::new(RichText::new(w).size(12.0).color(p.warn)).wrap());
                }
                if read.rules.is_empty() {
                    ui.add(egui::Label::new(RichText::new(t.parsed_none).size(12.5).color(p.muted_fg)).wrap());
                    return;
                }
                // (What is switched off holds nothing.)
                let live = || read.rules.iter().zip(&read.lines).filter(|(r, _)| r.enabled).flat_map(|(_, l)| l);
                let (all, held) = (live().count(), live().filter(|(l, _)| !l.items.is_empty()).count());
                let head = t.parsed.replace("{n}", &read.rules.iter().filter(|r| r.enabled).count().to_string()).replace("{held}", &held.to_string()).replace("{all}", &all.to_string());
                ui.add(egui::Label::new(crate::style::strong(head, 13.0).color(p.fg)).wrap());
                for (i, (r, lines)) in read.rules.iter().zip(&read.lines).enumerate() {
                    ui.add_space(8.0);
                    rule_line(ui, t, i, r);
                    ui.add_space(2.0);
                    for l in lines.iter().take(LINES_SHOWN) {
                        reading_row(ui, t, l, vi, r.enabled);
                    }
                    if lines.len() > LINES_SHOWN {
                        crate::style::collapsing(RichText::new(t.more_lines.replace("{n}", &(lines.len() - LINES_SHOWN).to_string())).size(12.0)).id_salt(("rule-lines", i)).show(ui, |ui| {
                            for l in &lines[LINES_SHOWN..] {
                                reading_row(ui, t, l, vi, r.enabled);
                            }
                        });
                    }
                }
            },
        );
        self.try_box(ui, t, vi, cfg);
        if let Some((title, text)) = add.filter(|_| !closed) {
            let doc = self.doc.get_or_insert_with(String::new);
            if !doc.is_empty() && !doc.ends_with("\n\n") {
                doc.push_str(if doc.ends_with('\n') { "\n" } else { "\n\n" });
            }
            doc.push_str(&format!("## {title}\n\n{}\n", text.trim()));
        }
        if discard {
            self.load(s, vi);
        }
        if open_editor {
            // Notepad edits the file itself. A new one starts with how it is
            // written, but only while nothing else stands here: unsaved words
            // are never lost to it.
            if !path.exists() && s.rules.is_empty() && self.untouched() {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let text = if vi { HEADER_VI } else { HEADER_EN };
                if std::fs::write(&path, text).is_ok() {
                    rules::saved(&path);
                    self.on_disk = text.to_string();
                    self.doc = Some(text.to_string());
                    self.stamp = stamp_of(&path);
                }
            }
            if self.dirty() || !path.exists() && self.unreadable.is_none() {
                self.say(t.save_first);
            } else {
                let _ = std::process::Command::new("notepad.exe").arg(&path).spawn();
            }
        }
        if review_now {
            let (clean, _) = rules::clean_hidden(self.doc.as_deref().unwrap_or(""));
            self.start_review(ui.ctx(), rt, state, rules::parse(&clean, "RULES.md"));
        }

        let review = self.review.lock().unwrap().clone();
        if let Some(result) = review {
            crate::style::section(ui, t.review_title, None, None, |ui| {
                if crate::style::icon_button(ui, Icon::X, "").clicked() {
                    *self.review.lock().unwrap() = None;
                }
            }, |ui| {
                let (text, color) = match &result {
                    Ok(text) => (text.as_str(), p.body),
                    Err(e) => (e.as_str(), p.danger),
                };
                ui.add(egui::Label::new(RichText::new(text).size(13.5).color(color)).wrap());
            });
        }

        let mut refresh = false;
        let mut action: Option<(PathBuf, bool)> = None;
        crate::style::section(
            ui,
            t.projects,
            self.projects.as_ref().map(Vec::len),
            Some(t.projects_help),
            |ui| {
                if crate::style::secondary_button(ui, Some(Icon::REFRESH), t.refresh).clicked() {
                    refresh = true;
                }
            },
            |ui| {
                let rows = self.projects.as_deref().unwrap_or_default();
                if rows.is_empty() && self.projects.is_some() {
                    ui.label(RichText::new(t.projects_none).size(12.5).color(p.muted_fg));
                }
                for (n, row) in rows.iter().enumerate() {
                    if n > 0 {
                        crate::style::row_rule(ui);
                    }
                    // Buttons on the right first; the path takes what is left, cut short.
                    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 30.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if row.file.trusted {
                            if crate::style::secondary_button(ui, Some(Icon::X), t.revoke).clicked() {
                                action = Some((row.file.path.clone(), false));
                            }
                        } else if crate::style::primary_button(ui, Some(Icon::CHECK), t.approve).clicked() {
                            action = Some((row.file.path.clone(), true));
                        }
                        if crate::style::icon_button(ui, Icon::FOLDER_OPEN, t.open_folder).clicked() {
                            crate::platform::open(&row.file.path.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default());
                        }
                        ui.label(RichText::new(t.n_rules.replace("{n}", &row.rules.to_string())).size(12.0).color(p.muted_fg));
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let (text, fg, bg) = match (row.file.trusted, row.file.changed) {
                                (true, _) => (t.approved, p.ok, p.ok.gamma_multiply(0.14)),
                                (false, true) => (t.changed, p.warn, p.warn.gamma_multiply(0.14)),
                                _ => (t.not_approved, p.muted_fg, p.secondary),
                            };
                            crate::style::badge(ui, text, fg, bg);
                            ui.add(egui::Label::new(RichText::new(row.file.path.display().to_string()).size(13.0).color(p.fg)).truncate()).on_hover_text(row.file.path.display().to_string());
                        });
                    });
                    if row.file.hidden > 0 {
                        ui.label(RichText::new(t.hidden.replace("{n}", &row.file.hidden.to_string())).size(12.0).color(p.warn));
                    }
                    crate::style::collapsing(RichText::new(t.show_text).size(12.5)).id_salt(("project-rules", n)).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(row.file.text.trim()).size(12.5).color(p.body).monospace()).wrap());
                    });
                }
            },
        );
        if let Some((path, approve)) = action {
            if let Some(row) = self.projects.as_ref().and_then(|r| r.iter().find(|r| r.file.path == path)) {
                let _ = if approve { rules::trust(&row.file) } else { rules::distrust(&path) };
            }
            refresh = true;
        }
        if refresh {
            self.find_projects(ui.ctx(), cfg);
        }
        ui.add(egui::Label::new(RichText::new(t.save_note).size(12.0).color(p.muted_fg)).wrap());
    }

    /// Reads the text in the editor again once it stood still for a moment. The
    /// marks of the text before stay until the new ones are there.
    fn read_again(&mut self, ctx: &egui::Context, vi: bool) {
        const STILL: Duration = Duration::from_millis(300);
        if let Some(rx) = &self.reading {
            match rx.try_recv() {
                Ok(r) => {
                    (self.read, self.tried, self.reading) = (Some(r), None, None);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(_) => self.reading = None,
            }
        }
        let doc = self.doc.as_deref().unwrap_or("");
        if self.read.as_ref().is_some_and(|r| r.of == doc && r.vi == vi) {
            return;
        }
        if self.read.is_some() {
            let since = match &self.typed {
                Some((d, at)) if d == doc => at.elapsed(),
                _ => {
                    self.typed = Some((doc.to_string(), Instant::now()));
                    Duration::ZERO
                }
            };
            if since < STILL {
                ctx.request_repaint_after(STILL - since);
                return;
            }
        }
        if doc.len() <= QUICK {
            (self.read, self.tried) = (Some(ReadAs::new(doc, vi)), None);
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (text, ctx) = (doc.to_string(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(ReadAs::new(&text, vi));
            ctx.request_repaint();
        });
        self.reading = Some(rx);
    }

    /// An answer or a command against the rules in the editor.
    fn try_box(&mut self, ui: &mut egui::Ui, t: &RulesTr, vi: bool, cfg: &Config) {
        if self.read.as_ref().is_none_or(|r| r.rules.is_empty()) {
            return;
        }
        let p = *crate::style::palette(ui);
        crate::style::section(ui, t.try_title, None, Some(t.try_help), |_| {}, |ui| {
            ui.add(crate::style::line_edit(&mut self.sample).hint_text(t.try_hint).desired_width(f32::INFINITY));
            let sample = self.sample.trim();
            if sample.is_empty() {
                return;
            }
            // Not with every letter: many rules take their time.
            const STILL: Duration = Duration::from_millis(250);
            let since = match &self.sampled {
                Some((s, at)) if s == sample => at.elapsed(),
                _ => {
                    self.sampled = Some((sample.to_string(), Instant::now()));
                    Duration::ZERO
                }
            };
            let stale = self.tried.as_ref().is_none_or(|(s, _)| s != sample);
            if stale && since < STILL {
                ui.ctx().request_repaint_after(STILL - since);
            }
            if stale && since >= STILL {
                let live: Vec<Rule> = self.read.iter().flat_map(|r| &r.rules).filter(|r| r.enabled).cloned().collect();
                let found = rules::try_out(sample, &live, std::path::Path::new(&cfg.agents.defaults.workspace), vi);
                self.tried = Some((sample.to_string(), found));
            }
            let Some((_, found)) = &self.tried else { return };
            ui.add_space(4.0);
            if found.is_empty() {
                ui.add(egui::Label::new(RichText::new(t.try_nothing).size(12.5).color(p.muted_fg)).wrap());
            }
            for f in found {
                ui.add(egui::Label::new(RichText::new(f).size(12.5).color(p.body)).wrap());
            }
        });
    }

    fn start_review(&self, ctx: &egui::Context, rt: &Runtime, state: &Arc<AppState>, list: Vec<Rule>) {
        *self.reviewing.lock().unwrap() = true;
        *self.review.lock().unwrap() = None;
        let (out, flag, st, ctx) = (self.review.clone(), self.reviewing.clone(), state.clone(), ctx.clone());
        let live: Vec<Rule> = list.into_iter().filter(|r| r.enabled).collect();
        rt.spawn(async move {
            let r = rules::review(&st, &live).await;
            *out.lock().unwrap() = Some(r);
            *flag.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }
}

/// Lines of one rule on show; the rest folds.
const LINES_SHOWN: usize = 12;

/// One parsed rule: its number, name, and where and when it holds.
fn rule_line(ui: &mut egui::Ui, t: &RulesTr, i: usize, r: &Rule) {
    let p = *crate::style::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let title = if r.title.trim().is_empty() { t.untitled } else { r.title.trim() };
        ui.label(crate::style::strong(format!("{}. {title}", i + 1), 13.0).color(if r.enabled { p.fg } else { p.muted_fg }));
        let scope = match r.scope.as_str() {
            "app" => t.scope_app,
            "channels" => t.scope_channels,
            _ => t.scope_all,
        };
        crate::style::badge(ui, scope, p.muted_fg, p.secondary);
        let short = |l: &[String]| {
            let all = l.join(", ");
            if all.chars().count() > 40 { format!("{}…", all.chars().take(39).collect::<String>()) } else { all }
        };
        if !r.globs.is_empty() {
            crate::style::badge(ui, &t.for_files.replace("{g}", &short(&r.globs)), p.muted_fg, p.secondary).on_hover_text(r.globs.join(", "));
        }
        if !r.when.is_empty() {
            crate::style::badge(ui, &t.about.replace("{w}", &short(&r.when)), p.muted_fg, p.secondary).on_hover_text(r.when.join(", "));
        }
        if r.pin {
            crate::style::badge(ui, t.pinned, p.muted_fg, p.secondary);
        }
        if !r.enabled {
            crate::style::badge(ui, t.off, p.muted_fg, p.secondary);
        }
        if r.text.contains('«') {
            crate::style::badge(ui, t.placeholders, p.warn, p.warn.gamma_multiply(0.14));
        }
        let chars = r.text.chars().count();
        if chars > 4_000 {
            ui.label(RichText::new(t.long.replace("{n}", &chars.to_string())).size(12.0).color(p.warn));
        }
    });
}

/// One line of a rule: enforced or told, its words, and what code does or why
/// it can do nothing (`done`). Of a rule that is switched off only the words.
fn reading_row(ui: &mut egui::Ui, t: &RulesTr, (l, done): &(Line, String), vi: bool, on: bool) {
    let p = *crate::style::palette(ui);
    if !on {
        ui.add(egui::Label::new(RichText::new(l.text.chars().take(240).collect::<String>()).size(12.5).color(p.muted_fg)).wrap());
        return;
    }
    let (mark, fg, bg) = match l.reading {
        Reading::Enforced => (t.by_code, p.ok, p.ok.gamma_multiply(0.14)),
        Reading::Partly => (t.in_part, p.warn, p.warn.gamma_multiply(0.14)),
        Reading::Told(_) => (t.told, p.muted_fg, p.secondary),
    };
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 1.0);
        // The marks stand in a column of their own.
        let column = if vi { 72.0 } else { 104.0 };
        ui.allocate_ui_with_layout(egui::vec2(column, 20.0), egui::Layout::left_to_right(egui::Align::Min), |ui| {
            ui.set_min_width(column);
            crate::style::badge(ui, mark, fg, bg);
        });
        ui.vertical(|ui| {
            let words = if l.text.chars().count() > 240 { format!("{}…", l.text.chars().take(239).collect::<String>()) } else { l.text.clone() };
            ui.add(egui::Label::new(RichText::new(words).size(12.5).color(p.body)).wrap());
            // "Told to the AI" alone says the mark already.
            let told_only = matches!(l.reading, Reading::Told(Why::Meaning | Why::Asked)) && l.under.is_empty();
            if !told_only {
                ui.add(egui::Label::new(RichText::new(done).size(12.0).color(p.muted_fg)).wrap());
            }
            if !l.hint.is_empty() {
                ui.add(egui::Label::new(RichText::new(format!("{}: {}", t.hint, l.hint)).size(12.0).color(p.muted_fg)).wrap());
            }
        });
    });
    ui.add_space(3.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_leave_the_figures_to_the_owner_and_read_as_rules() {
        for (title, text, scope) in TEMPLATES_VI.iter().chain(TEMPLATES_EN.iter()) {
            assert!(!title.is_empty() && text.contains('«'), "{title}");
            assert!(scope.is_empty() || rules::SCOPES.contains(scope));
            let r = rules::parse(&format!("## {title}\n\n{text}"), "RULES.md");
            assert_eq!(r.len(), 1, "{title}");
        }
        let care = rules::parse(&format!("## x\n\n{}", TEMPLATES_VI[2].1), "RULES.md");
        assert_eq!(care[0].scope, "channels");
        // The header is a comment: a new file holds no rule yet.
        assert!(rules::parse(HEADER_VI, "RULES.md").is_empty() && rules::parse(HEADER_EN, "RULES.md").is_empty());
    }

    #[test]
    fn harness_templates_are_held_by_code_as_they_say() {
        for templates in [&HARNESS_TEMPLATES_VI, &HARNESS_TEMPLATES_EN] {
            let read = |k: usize| rules::parse(&format!("## {}\n\n{}", templates[k].0, templates[k].1), "RULES.md").remove(0);
            let held = |r: &Rule| r.readings().iter().filter(|l| !l.items.is_empty()).count();
            let (exec, code, safe) = (read(0), read(1), read(2));
            assert!(exec.pin && exec.format.as_deref() == Some("direct") && exec.globs.is_empty());
            assert!(code.pin && code.globs.len() == 8 && code.format.is_none());
            assert!(held(&code) >= 4, "{:#?}", code.readings());
            assert!(held(&safe) >= 5, "{:#?}", safe.readings());
            let d = std::env::temp_dir();
            let stops = |r: &Rule, what: &str| !rules::try_out(what, std::slice::from_ref(r), &d, true).is_empty();
            assert!(stops(&code, "git push origin main") && stops(&code, "npm install lodash") && !stops(&code, "npm test"));
            assert!(stops(&safe, "git push --force") && stops(&safe, "cat server.pem") && !stops(&safe, "git push"));
        }
        // What the sales template says about discounts holds with its figure.
        for t in [&TEMPLATES_VI, &TEMPLATES_EN] {
            let sales = rules::parse(&format!("## x\n\n{}", t[1].1), "RULES.md").remove(0);
            assert!(sales.readings().iter().any(|l| l.text.contains('%') && !l.items.is_empty()), "{:#?}", sales.readings());
        }
    }

    #[test]
    fn every_line_of_the_header_is_one_that_works() {
        // The lines as they stand in the note a new file begins with: whoever
        // copies one under a heading gets what it says.
        for (header, places) in [(HEADER_VI, "Quy tắc có hiệu lực ở đâu"), (HEADER_EN, "Where and when a rule holds")] {
            let (held, placed) = header.split_once(places).unwrap();
            let lines = |part: &'static str| part.lines().filter(|l| l.starts_with("  ")).map(str::trim).collect::<Vec<_>>();
            assert_eq!((lines(held).len(), lines(placed).len()), (18, 5));
            for l in lines(held) {
                assert!(!l.contains("  "), "one line, one thing: {l}");
                let text = format!("## x\n{l}");
                let r = rules::parse(&text, "RULES.md").remove(0);
                // (What a program sends or fetches by itself is seen in part.)
                let held = |l: &rules::Line| matches!(l.reading, Reading::Enforced | Reading::Partly) && !l.items.is_empty();
                assert!(r.text.is_empty() && r.unread.is_empty() && r.readings().iter().all(held), "{l:?} is not read as a line for code: {:?}", r.readings());
                assert!(rules::lint(&text).is_empty(), "{:?}", rules::lint(&text));
            }
            let all = rules::parse(&format!("## x\n{}\nMột câu.", lines(placed).join("\n")), "RULES.md").remove(0);
            assert_eq!((all.text.as_str(), all.scope.as_str(), all.globs.len(), all.when.len(), all.pin, all.enabled), ("Một câu.", "channels", 2, 2, true, false));
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_never_written_over() {
        // Saved in ANSI by another editor: "Không" in Windows-1258.
        let ansi: &[u8] = &[b'#', b'#', b' ', b'A', b'\n', b'K', b'h', 0xF4, b'n', b'g', b' ', b'p', b'u', b's', b'h', b'.', 0xD2, 0xE0];
        let path = rules::global_file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, ansi).unwrap();
        let (mut page, mut s) = (RulesPage::default(), Settings::default());
        page.load(&s, true);
        assert!(page.unreadable.is_some() && page.doc.is_none());
        // Nothing to write: the other settings can be saved.
        assert_eq!(page.commit(&mut s), Ok(()));
        // Nor when the text here is the one that was read.
        std::fs::write(&path, "## A\nx\n").unwrap();
        let mut same = RulesPage::default();
        same.load(&s, true);
        std::fs::write(&path, ansi).unwrap();
        assert_eq!((same.commit(&mut s), std::fs::read(&path).unwrap()), (Ok(()), ansi.to_vec()));
        // A text that got into the editor all the same stays out of the file.
        page.doc = Some("## Mẫu\n\nLịch sự.\n".into());
        assert!(page.commit(&mut s).is_err() && page.commit(&mut s).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), ansi);
        // The same when it became unreadable behind an open page.
        std::fs::write(&path, "## A\nx\n").unwrap();
        let mut page = RulesPage::default();
        page.load(&s, true);
        page.doc = Some("## A\ny\n".into());
        std::fs::write(&path, ansi).unwrap();
        assert!(page.commit(&mut s).is_err() && page.commit(&mut s).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), ansi);
        let _ = std::fs::remove_file(&path);
        // The note a new file begins with is nothing anybody has written: no
        // file is made of it, and one that is put there is read.
        let mut new = RulesPage::default();
        new.load(&s, true);
        assert!(new.untouched() && !new.dirty());
        assert_eq!((new.commit(&mut s), path.exists()), (Ok(()), false));
        // A template that was added is something: "Open in Notepad" asks to save.
        new.doc.as_mut().unwrap().push_str("## Bán hàng\n\nGiảm giá tối đa 10%.\n");
        assert!(!new.untouched() && new.dirty());
        assert_eq!((new.commit(&mut s), std::fs::read_to_string(&path).unwrap().contains("tối đa 10%")), (Ok(()), true));
        // Left with words that were not saved: they stand there again, once.
        drop(new);
        let open = || { let mut p = RulesPage::default(); p.open(&Settings::default(), true); p };
        assert!(!open().dirty(), "all was saved");
        let mut page = open();
        page.doc.as_mut().unwrap().push_str("Chưa lưu.\n");
        drop(page);
        let mut page = open();
        assert!(page.dirty() && page.doc.as_deref().unwrap().ends_with("Chưa lưu.\n"));
        // Changed in Notepad meanwhile: said once, and only the Save behind it
        // writes over it; without anything typed the file is read again.
        std::fs::write(&path, "## B\nTrong Notepad.\n").unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(SystemTime::now() + Duration::from_secs(5)).unwrap();
        assert!(page.commit(&mut s).is_err());
        assert!(page.stamp != stamp_of(&path), "it is still the text of before");
        assert_eq!((page.commit(&mut s), std::fs::read_to_string(&path).unwrap().ends_with("Chưa lưu.\n")), (Ok(()), true));
        assert!(!open().dirty());
        let _ = std::fs::remove_file(&path);
    }
}
