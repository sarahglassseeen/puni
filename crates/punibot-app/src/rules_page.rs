//! Settings → Rules: the owner's `RULES.md` (`punibot_core::rules`), which PUNI
//! follows before every other instruction, the rule files of projects waiting
//! for approval, and how the rules are enforced: the reminder next to every
//! message, the checks in code, and the checks of answers and actions.

use eframe::egui::{self, RichText};
use punibot_core::config::Config;
use punibot_core::rules::{self, Rule, Settings};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::icons::Icon;

crate::tr_table! {
    pub struct RulesTr ("rules") {
        nav: "Quy tắc", "Rules";
        subtitle: "Tệp RULES.md: những điều PUNI luôn phải theo, trước mọi yêu cầu khác.", "RULES.md: what PUNI always follows, before any other request.";
        enforce: "Cách áp dụng", "How they are enforced";
        enforce_help: "Quy tắc đứng đầu lời nhắc hệ thống, trên cả yêu cầu trong chat, hướng dẫn dự án và nội dung từ web hay tệp. Không ai gỡ được quy tắc bằng tin nhắn, kể cả bạn: chỉ sửa ở đây.", "The rules head the system prompt, above requests in a chat, project instructions and anything from the web or files. Nobody can lift a rule with a message, you included: they change only here.";
        enabled: "Dùng quy tắc", "Use the rules";
        remind: "Nhắc lại quy tắc cạnh mỗi tin nhắn", "Remind the model of the rules next to every message";
        reanchor: "Neo lại quy tắc giữa vòng công cụ & sau nén ngữ cảnh", "Re-anchor rules during tool loops & after compaction";
        reanchor_help: "Chèn nhắc lại ngắn (<system-reminder>) khi agent gọi nhiều vòng công cụ, sau khi ngữ cảnh bị nén, hoặc khi có quy tắc ghim / khớp đường dẫn tệp. Không lưu vào lịch sử chat.", "Injects a short <system-reminder> during multi-step tool loops, after context compaction, or when a pinned/glob-scoped rule applies. Never saved to chat history.";
        check: "Kiểm tra mỗi câu trả lời trước khi hiện hoặc gửi đi", "Check every answer before it is shown or sent";
        check_help: "Một lượt gọi model riêng, không suy nghĩ dài, đối chiếu câu trả lời với quy tắc; câu sai được trả lại để viết lại trước khi bạn hay khách thấy. Câu trả lời hiện ra một lần thay vì từng chữ.", "A separate, quick model call compares the answer with the rules; one that breaks a rule is written again before you or a customer sees it. Answers appear at once instead of word by word.";
        check_actions: "Kiểm tra cả hành động trước khi chạy (gửi tin, chạy lệnh, sửa tệp)", "Also check actions before they run (messages, commands, file changes)";
        check_actions_help: "Các dòng Cấm/Cấm lệnh/Cấm sửa luôn được máy chặn, không cần model. Bật mục này để model xét thêm những hành động mà không dòng nào nói thẳng: một lượt kiểm tra cho mỗi vòng có hành động.", "Forbidden/Never run/Never change lines are always enforced by the app itself, without a model. Turn this on to let a model judge the actions no line names outright: one check per round of actions.";
        check_model: "Model kiểm tra", "Checking model";
        check_model_same: "Model của chat", "The chat's model";
        check_model_help: "Nên chọn model mạnh: model kiểm tra yếu sẽ bỏ sót lỗi hoặc bắt nhầm.", "Pick a strong model: a weak checker misses mistakes or flags good answers.";
        rewrites: "Số lần viết lại tối đa", "Rewrites at most";
        block: "Câu thay thế khi câu trả lời vẫn sai quy tắc sau khi viết lại", "What is said instead of an answer that still breaks a rule after its rewrites";
        block_help: "Câu trả lời sai quy tắc, hoặc không kiểm tra được, không bao giờ được hiện hay gửi đi: câu này đứng thay vào chỗ đó.", "An answer that breaks a rule, or that could not be checked, is never shown or sent: this stands in its place.";
        fallback_hint: "Xin lỗi, mình không thể trả lời điều này theo quy định đang áp dụng.", "Sorry, I can't answer that under the rules that apply here.";
        file: "RULES.md của bạn", "Your RULES.md";
        file_help: "Mỗi tiêu đề ## là một quy tắc; quy tắc ở trên được ưu tiên khi mâu thuẫn. Ngay dưới tiêu đề có thể thêm các dòng máy kiểm tra: Áp dụng: kênh chat · Cấm: \"cụm từ\" · Bắt buộc: \"ý chính\" · Định dạng: json|code|markdown|ngắn gọn|thẳng thắn|vi|en · Cấm lệnh: git push · Cấm sửa: C:\\KeToan\\** · Đường dẫn: *.rs, *.ts · Ghim: có. Sửa ở đây hoặc trong Notepad.", "Every ## heading is one rule; the one higher up wins when two disagree. Right under a heading, lines the app enforces itself: Applies: chat channels · Forbidden: \"phrase\" · Required: \"key point\" · Format: json|code|markdown|concise|direct|vi|en · Never run: git push · Never change: C:\\Books\\** · Paths: *.rs, *.ts · Pin: yes. Edit here or in Notepad.";
        open_editor: "Mở bằng Notepad", "Open in Notepad";
        open_folder: "Mở thư mục", "Show in folder";
        from_template: "Thêm mẫu", "Add a template";
        tpl_tax: "Thuế & hoá đơn", "Tax & invoices";
        tpl_sales: "Bán hàng", "Sales";
        tpl_care: "Chăm sóc khách hàng", "Customer care";
        tpl_harness_exec: "Kỷ luật thực thi (Harness)", "Execution discipline (Harness)";
        tpl_harness_code: "Chuẩn lập trình (Coding Harness)", "Coding standards (Coding Harness)";
        tpl_blank: "Quy tắc trống", "Blank rule";
        blank_title: "Quy tắc mới", "New rule";
        parsed: "PUNI đọc được {n} quy tắc", "PUNI reads {n} rules";
        parsed_none: "Chưa có quy tắc nào: viết một tiêu đề ## rồi nội dung bên dưới, hoặc thêm mẫu.", "No rules yet: write a ## heading with the rule under it, or add a template.";
        untitled: "Chung", "General";
        scope_all: "Mọi nơi", "Everywhere";
        scope_app: "Trong app", "In the app";
        scope_channels: "Kênh chat", "Chat channels";
        n_forbidden: "{n} cụm từ cấm", "{n} forbidden phrases";
        n_required: "{n} mục bắt buộc", "{n} required";
        fmt_badge: "Định dạng: {f}", "Format: {f}";
        n_commands: "{n} lệnh cấm", "{n} blocked commands";
        n_paths: "{n} chỗ cấm sửa", "{n} protected paths";
        n_globs: "{n} mẫu đường dẫn", "{n} path globs";
        pinned: "Ghim", "Pinned";
        off: "Đang tắt", "Off";
        placeholders: "Còn chỗ «…» chưa điền", "Has «…» to fill in";
        long: "Dài {n} ký tự: quy tắc quá dài thì khó theo sát, nên tách nhỏ.", "{n} characters long: very long rules are hard to follow closely, split them.";
        hidden: "Đã bỏ {n} ký tự ẩn (ký tự đảo chiều, không độ rộng) khỏi tệp.", "Removed {n} hidden characters (direction marks, zero-width) from the file.";
        unsaved: "Chưa lưu", "Not saved";
        unreadable: "Không đọc được RULES.md: {e}. Mở bằng Notepad và lưu lại dạng UTF-8; PUNI sẽ không ghi đè lên tệp này.", "RULES.md cannot be read: {e}. Open it in Notepad and save it as UTF-8; PUNI does not write over it.";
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
        save_note: "Bấm Lưu để ghi RULES.md và áp dụng; quy tắc có hiệu lực từ lượt trả lời tiếp theo.", "Press Save to write RULES.md and apply it; the rules count from the next answer on.";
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
- Giảm giá tối đa «10»% trên giá niêm yết; cao hơn phải xin ý kiến «người duyệt».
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
- At most «10»% off the list price; more needs «approver»'s consent.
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
const HARNESS_TEMPLATES_VI: [(&str, &str, &str); 2] = [
    (
        "Kỷ luật thực thi (Harness)",
        "Ghim: có
Định dạng: thẳng thắn

Áp dụng cho mọi tác vụ hợp lệ theo các quy tắc đang bật.

- Thực thi trực tiếp, đầy đủ và trọn vẹn ngay trong lượt trả lời; không cắt bớt bằng chỗ trống hay \"...\" để bỏ dở.
- Không thuyết giáo, không rào đón dư thừa, không tự bịa lời từ chối hay phản biện khi không có quy tắc nào cấm.
- Tuân thủ nghiêm ngặt quy tắc và định dạng yêu cầu; nếu thiếu dữ kiện bắt buộc thì nêu ngắn gọn đúng phần thiếu rồi vẫn hoàn tất phần làm được.",
        "",
    ),
    (
        "Chuẩn lập trình (Coding Harness)",
        "Ghim: có
Đường dẫn: *.rs, *.ts, *.tsx, *.py, *.go

Áp dụng khi đọc, sửa hoặc kiểm thử mã nguồn.

- Luôn đọc kỹ tệp và ngữ cảnh liên quan trước khi sửa; không đoán API, tên hàm hay hành vi chưa kiểm chứng.
- Thay đổi tối thiểu, đúng trọng tâm; giữ nguyên định dạng, chú thích, bài kiểm thử và hành vi hiện có ngoài phạm vi yêu cầu.
- Chạy kiểm thử hoặc biên dịch phù hợp để xác minh sau khi sửa trước khi báo hoàn tất; nêu rõ kết quả hoặc lỗi thực tế nếu còn.",
        "",
    ),
];

const HARNESS_TEMPLATES_EN: [(&str, &str, &str); 2] = [
    (
        "Execution discipline (Harness)",
        "Pin: yes
Format: direct

Applies to every task that complies with active rules.

- Execute directly, thoroughly, and completely in the turn; never truncate with placeholders or leave work unfinished.
- No lecturing, unnecessary hedging, or invented refusals or pushback when no rule forbids the request.
- Follow all active rules and requested formats strictly; if required facts are genuinely missing, state only what is missing while completing everything else possible.",
        "",
    ),
    (
        "Coding standards (Coding Harness)",
        "Pin: yes
Paths: *.rs, *.ts, *.tsx, *.py, *.go

Applies when reading, editing, or testing source code.

- Always read relevant files and surrounding context before editing; never guess unverified APIs, symbols, or behavior.
- Make minimal, surgical changes; preserve existing formatting, comments, tests, and unrelated behavior.
- Run relevant tests or build checks to verify edits before reporting done; report exact outcomes and any remaining failures plainly.",
        "",
    ),
];

/// What a new RULES.md begins with: how it is written (a comment, not a rule).
const HEADER_VI: &str = "<!--
Quy tắc PUNI luôn phải theo, trước mọi yêu cầu khác. Mỗi tiêu đề \"## \" là một quy tắc;
quy tắc ở trên được ưu tiên khi mâu thuẫn. Ngay dưới tiêu đề có thể thêm các dòng
(máy tự chặn, không cần model):
  Áp dụng: mọi nơi | trong app | kênh chat
  Cấm: \"cụm từ không bao giờ được viết\", \"…\"
  Bắt buộc: \"mục phải có trong câu trả lời\", \"…\"
  Định dạng: json | code | markdown | ngắn gọn | thẳng thắn | vi | en
  Cấm lệnh: git push, Remove-Item *
  Cấm sửa: C:\\KeToan\\**, *.xlsx
  Đường dẫn: *.rs, *.ts, src/**
  Ghim: có
  Trạng thái: tắt
Viết ngắn, rõ, có con số cụ thể. PUNI không đọc khung ghi chú này.
-->

";
const HEADER_EN: &str = "<!--
Rules PUNI always follows, before any other request. Every \"## \" heading is one rule;
the one higher up wins when two disagree. Right under a heading you may add lines the
app enforces itself, without a model:
  Applies: everywhere | in the app | chat channels
  Forbidden: \"a phrase never to write\", \"…\"
  Required: \"must appear in the answer\", \"…\"
  Format: json | code | markdown | concise | direct | vi | en
  Never run: git push, Remove-Item *
  Never change: C:\\Books\\**, *.xlsx
  Paths: *.rs, *.ts, src/**
  Pin: yes
  Status: off
Keep them short and clear, with figures. PUNI does not read this note.
-->

";

/// A project's rule file as the page lists it.
struct ProjectRow {
    file: rules::ProjectFile,
    rules: usize,
}

#[derive(Default)]
pub struct RulesPage {
    /// The text in the editor; `None` until the page was first shown, or
    /// while the file cannot be read (it is then never written over).
    doc: Option<String>,
    /// Why the file could not be read.
    unreadable: Option<String>,
    /// The file as it was read or written last.
    on_disk: String,
    stamp: Option<SystemTime>,
    note: Option<String>,
    review: Arc<Mutex<Option<Result<String, String>>>>,
    reviewing: Arc<Mutex<bool>>,
    projects: Option<Vec<ProjectRow>>,
    /// The words for a Save that would write over a file changed outside.
    conflict: Option<String>,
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

    fn dirty(&self) -> bool {
        self.doc.as_ref().is_some_and(|d| *d != self.on_disk)
    }

    /// Writes RULES.md when it was changed here; rules of older versions now
    /// stand in the file, so `config.json` no longer holds them. Called by Save.
    pub fn commit(&mut self, s: &mut Settings) -> Result<(), String> {
        let Some(doc) = self.doc.clone() else { return Ok(()) };
        let path = rules::global_file();
        // Written in Notepad (or by anything else) since it was read here: not
        // over it unasked. The next Save writes, as said.
        let now = stamp_of(&path);
        if now != self.stamp && (doc != self.on_disk || !path.exists()) {
            self.stamp = now;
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
            std::fs::rename(&tmp, &path).map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("RULES.md: {e}")
            })?;
            self.on_disk = doc;
            self.stamp = stamp_of(&path);
        }
        s.rules.clear();
        Ok(())
    }

    fn find_projects(&mut self, cfg: &Config) {
        let mut folders: Vec<String> = punibot_core::workspaces::read_workspace_state().recent_projects;
        folders.push(cfg.agents.defaults.workspace.clone());
        let mut rows: Vec<ProjectRow> = Vec::new();
        for f in folders {
            for file in rules::project_files(std::path::Path::new(&f)) {
                if !rows.iter().any(|r| r.file.path == file.path) {
                    let n = rules::parse(&file.text, "").len();
                    rows.push(ProjectRow { file, rules: n });
                }
            }
        }
        self.projects = Some(rows);
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &RulesTr, vi: bool, rt: &Runtime, state: &Arc<AppState>, s: &mut Settings, cfg: &Config) {
        let p = *crate::style::palette(ui);
        let path = rules::global_file();
        self.conflict = Some(t.changed_outside.to_string());
        if self.doc.is_none() && (self.unreadable.is_none() || stamp_of(&path) != self.stamp) {
            self.load(s, vi);
        }
        // Changed in Notepad meanwhile: read again, unless it is being edited here.
        if self.doc.is_some() && !self.dirty() && self.stamp.is_some() && stamp_of(&path) != self.stamp {
            self.load(s, vi);
            self.note = Some(t.reloaded.to_string());
        }
        if self.projects.is_none() {
            self.find_projects(cfg);
        }

        crate::style::section(ui, t.enforce, None, Some(t.enforce_help), |_| {}, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            crate::style::toggle_row(ui, &mut s.enabled, t.enabled);
            if !s.enabled {
                return;
            }
            crate::style::toggle_row(ui, &mut s.remind, t.remind);
            crate::style::toggle_row(ui, &mut s.reanchor, t.reanchor);
            ui.add(egui::Label::new(RichText::new(t.reanchor_help).size(12.0).color(p.muted_fg)).wrap());
            crate::style::toggle_row(ui, &mut s.check, t.check);
            ui.add(egui::Label::new(RichText::new(t.check_help).size(12.0).color(p.muted_fg)).wrap());
            crate::style::toggle_row(ui, &mut s.check_actions, t.check_actions);
            ui.add(egui::Label::new(RichText::new(t.check_actions_help).size(12.0).color(p.muted_fg)).wrap());
            if s.check || s.check_actions {
                ui.add_space(4.0);
                let choices = punibot_core::config::model_choices(cfg);
                let label_of = |name: &str| choices.iter().find(|c| c.name == name).map(|c| format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)));
                crate::style::field_row(ui, t.check_model, |ui| {
                    let label = label_of(&s.check_model).unwrap_or_else(|| t.check_model_same.to_string());
                    crate::style::combo("rules-check-model").selected_text(label).width(300.0).height(380.0).show_ui(ui, |ui| {
                        crate::style::menu_value(ui, &mut s.check_model, String::new(), t.check_model_same);
                        for c in &choices {
                            crate::style::menu_value(ui, &mut s.check_model, c.name.clone(), format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)));
                        }
                    });
                });
                ui.add(egui::Label::new(RichText::new(t.check_model_help).size(12.0).color(p.muted_fg)).wrap());
            }
            if s.check {
                crate::style::row_rule(ui);
                crate::style::field_row(ui, t.rewrites, |ui| {
                    let options = ["1", "2", "3", "4", "5"];
                    let sel = (s.max_rewrites.clamp(1, 5) - 1) as usize;
                    if let Some(i) = crate::style::segmented(ui, "rules-rewrites", &options, sel) {
                        s.max_rewrites = i as u32 + 1;
                    }
                });
                // An answer that still breaks a rule is always replaced: only the words are chosen here.
                crate::style::row_rule(ui);
                ui.label(RichText::new(t.block).size(13.0).color(p.fg));
                ui.add(crate::style::line_edit(&mut s.fallback).hint_text(t.fallback_hint).desired_width(f32::INFINITY));
                ui.add(egui::Label::new(RichText::new(t.block_help).size(12.0).color(p.muted_fg)).wrap());
            }
        });

        let reviewing = *self.reviewing.lock().unwrap();
        let (mut add, mut open_editor, mut review_now) = (None::<(String, String)>, false, false);
        let dirty = self.dirty();
        crate::style::section(
            ui,
            t.file,
            None,
            Some(t.file_help),
            |ui| {
                let menu = crate::style::secondary_button(ui, Some(Icon::PLUS), t.from_template);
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
                    for (name, (title, text, _)) in [t.tpl_harness_exec, t.tpl_harness_code].iter().zip(harness.iter()) {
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
                let review = ui.add_enabled_ui(!reviewing, |ui| crate::style::secondary_button(ui, Some(Icon::SHIELD_CHECK), if reviewing { t.reviewing } else { t.review })).inner;
                if review.on_hover_text(t.review_help).clicked() {
                    review_now = true;
                }
            },
            |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new(path.display().to_string()).size(12.0).color(p.muted_fg).monospace()).truncate());
                    if dirty {
                        crate::style::badge(ui, t.unsaved, p.warn, p.warn.gamma_multiply(0.14));
                    }
                });
                if let Some(n) = self.note.take() {
                    ui.label(RichText::new(n).size(12.0).color(p.muted_fg));
                }
                if let Some(e) = &self.unreadable {
                    ui.add(egui::Label::new(RichText::new(t.unreadable.replace("{e}", e)).size(12.5).color(p.danger)).wrap());
                }
                ui.add_space(4.0);
                if let Some(doc) = self.doc.as_mut() {
                    ui.add(egui::TextEdit::multiline(doc).code_editor().desired_rows(16).desired_width(f32::INFINITY).font(egui::FontId::monospace(13.0)));
                }
                ui.add_space(8.0);
                let (clean, hidden) = rules::clean_hidden(self.doc.as_deref().unwrap_or(""));
                let parsed = rules::parse(&clean, "RULES.md");
                if hidden > 0 {
                    ui.label(RichText::new(t.hidden.replace("{n}", &hidden.to_string())).size(12.0).color(p.warn));
                }
                for w in rules::lint(&clean) {
                    ui.add(egui::Label::new(RichText::new(w).size(12.0).color(p.warn)).wrap());
                }
                if parsed.is_empty() {
                    ui.add(egui::Label::new(RichText::new(t.parsed_none).size(12.5).color(p.muted_fg)).wrap());
                } else {
                    ui.label(crate::style::strong(t.parsed.replace("{n}", &parsed.len().to_string()), 13.0).color(p.fg));
                    ui.add_space(2.0);
                    for (i, r) in parsed.iter().enumerate() {
                        rule_line(ui, t, i, r);
                    }
                }
            },
        );
        if let Some((title, text)) = add {
            let doc = self.doc.get_or_insert_with(String::new);
            if !doc.is_empty() && !doc.ends_with("\n\n") {
                doc.push_str(if doc.ends_with('\n') { "\n" } else { "\n\n" });
            }
            doc.push_str(&format!("## {title}\n\n{}\n", text.trim()));
        }
        if open_editor {
            // Notepad edits the file itself. A new one starts with how it is
            // written; unsaved words here are never lost to it.
            if !path.exists() && s.rules.is_empty() && self.unreadable.is_none() {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let text = if vi { HEADER_VI } else { HEADER_EN };
                if std::fs::write(&path, text).is_ok() {
                    self.on_disk = text.to_string();
                    self.doc = Some(text.to_string());
                    self.stamp = stamp_of(&path);
                }
            }
            if self.dirty() {
                self.note = Some(t.save_first.to_string());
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
                if rows.is_empty() {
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
            self.find_projects(cfg);
        }
        ui.add(egui::Label::new(RichText::new(t.save_note).size(12.0).color(p.muted_fg)).wrap());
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

/// One parsed rule: its number, name and what is enforced of it.
fn rule_line(ui: &mut egui::Ui, t: &RulesTr, i: usize, r: &Rule) {
    let p = *crate::style::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let title = if r.title.trim().is_empty() { t.untitled } else { r.title.trim() };
        ui.label(RichText::new(format!("{}. {title}", i + 1)).size(13.0).color(if r.enabled { p.fg } else { p.muted_fg }));
        let scope = match r.scope.as_str() {
            "app" => t.scope_app,
            "channels" => t.scope_channels,
            _ => t.scope_all,
        };
        crate::style::badge(ui, scope, p.muted_fg, p.secondary);
        if r.pin {
            crate::style::badge(ui, t.pinned, p.accent, p.accent.gamma_multiply(0.18));
        }
        for (n, label) in [
            (r.forbidden.len(), t.n_forbidden),
            (r.required.len(), t.n_required),
            (r.deny_commands.len(), t.n_commands),
            (r.deny_paths.len(), t.n_paths),
            (r.globs.len(), t.n_globs),
        ] {
            if n > 0 {
                crate::style::badge(ui, &label.replace("{n}", &n.to_string()), p.accent, p.accent.gamma_multiply(0.12));
            }
        }
        if let Some(fmt) = r.format.as_deref().filter(|s| !s.is_empty()) {
            crate::style::badge(ui, &t.fmt_badge.replace("{f}", fmt), p.accent, p.accent.gamma_multiply(0.12));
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
    fn harness_templates_parse_with_expected_directives() {
        for templates in [&HARNESS_TEMPLATES_VI, &HARNESS_TEMPLATES_EN] {
            assert_eq!(templates.len(), 2);
            for (title, text, scope) in templates {
                assert!(!title.is_empty());
                assert!(scope.is_empty() || rules::SCOPES.contains(scope));
                let parsed = rules::parse(&format!("## {title}\n\n{text}"), "RULES.md");
                assert_eq!(parsed.len(), 1, "{title}");
                assert!(parsed[0].pin, "{title} should be pinned");
            }
            let exec = rules::parse(&format!("## {}\n\n{}", templates[0].0, templates[0].1), "RULES.md");
            assert_eq!(exec[0].format.as_deref(), Some("direct"));
            assert!(exec[0].globs.is_empty());

            let code = rules::parse(&format!("## {}\n\n{}", templates[1].0, templates[1].1), "RULES.md");
            assert_eq!(code[0].globs, vec!["*.rs", "*.ts", "*.tsx", "*.py", "*.go"]);
            assert!(code[0].format.is_none());
        }
    }
}
