//! Interface text. Built-in languages are Vietnamese and English; more
//! languages come from JSON files in `<data>/lang/<code>.json`:
//!
//! ```json
//! { "name": "Français", "base": "en", "strings": { "new_chat": "Nouveau chat", "automations.title": "Automatisations" } }
//! ```
//!
//! Every string table is declared with [`tr_table!`]; keys of the main table
//! are plain field names, other tables prefix theirs (`automations.title`).
//! Missing keys fall back to the pack's `base` language. Settings → General
//! can write `template.json` with every key in English.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// The interface language: built in, or a JSON pack by file name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Lang {
    #[default]
    Vi,
    En,
    Custom(String),
}

impl From<String> for Lang {
    fn from(s: String) -> Self {
        match s.as_str() {
            "vi" | "" => Lang::Vi,
            "en" => Lang::En,
            other => Lang::Custom(other.to_string()),
        }
    }
}

impl From<Lang> for String {
    fn from(l: Lang) -> Self {
        match l {
            Lang::Vi => "vi".into(),
            Lang::En => "en".into(),
            Lang::Custom(c) => c,
        }
    }
}

impl Lang {
    /// Vietnamese, or a pack based on it. For everything that knows only the two
    /// built-in languages: the mascot, the island, what core says.
    pub fn is_vi(&self) -> bool {
        match self {
            Lang::Vi => true,
            Lang::En => false,
            Lang::Custom(code) => pack(code).base_vi(),
        }
    }

    /// The code of that language.
    pub fn base(&self) -> &'static str {
        if self.is_vi() { "vi" } else { "en" }
    }
}

/// A language pack loaded from `<data>/lang/<code>.json`.
pub struct Pack {
    pub name: String,
    base_vi: bool,
    strings: HashMap<String, &'static str>,
}

impl Pack {
    pub fn base_vi(&self) -> bool {
        self.base_vi
    }
    pub fn get(&self, key: &str) -> Option<&'static str> {
        self.strings.get(key).copied()
    }
}

pub fn lang_dir() -> std::path::PathBuf {
    punibot_core::config::data_dir().join("lang")
}

fn load_pack(code: &str) -> Pack {
    let text = std::fs::read_to_string(lang_dir().join(format!("{code}.json"))).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    let strings = v
        .get("strings")
        .and_then(|s| s.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), &*Box::leak(s.to_string().into_boxed_str()))))
                .collect()
        })
        .unwrap_or_default();
    Pack {
        name: v.get("name").and_then(|n| n.as_str()).unwrap_or(code).to_string(),
        base_vi: v.get("base").and_then(|b| b.as_str()) == Some("vi"),
        strings,
    }
}

/// The pack for `code`, loaded once.
pub fn pack(code: &str) -> &'static Pack {
    static PACKS: OnceLock<Mutex<HashMap<String, &'static Pack>>> = OnceLock::new();
    let mut packs = PACKS.get_or_init(Default::default).lock().unwrap();
    if let Some(p) = packs.get(code) {
        return p;
    }
    let p: &'static Pack = Box::leak(Box::new(load_pack(code)));
    packs.insert(code.to_string(), p);
    p
}

/// Language packs found in `<data>/lang` (code, display name).
pub fn custom_languages() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(lang_dir())
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let path = e.path();
                    let code = path.file_stem()?.to_string_lossy().to_string();
                    (path.extension()? == "json" && code != "template" && code != "vi" && code != "en").then(|| {
                        let name = pack(&code).name.clone();
                        (code, name)
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Declares a string table: `field: "Tiếng Việt", "English";` per line.
/// `prefix` ("" for the main table) namespaces the keys in language packs.
#[macro_export]
macro_rules! tr_table {
    ($vis:vis struct $name:ident ($prefix:literal) { $($field:ident : $vi:expr , $en:expr ;)* }) => {
        #[derive(Clone)]
        $vis struct $name { $(pub $field: &'static str,)* }

        impl $name {
            pub const VI: $name = $name { $($field: $vi,)* };
            pub const EN: $name = $name { $($field: $en,)* };
            /// (key, English text) of every string, for the pack template.
            pub const KEYS: &'static [(&'static str, &'static str)] = &[$((stringify!($field), $en),)*];
            pub const PREFIX: &'static str = $prefix;

            fn set_field(&mut self, key: &str, v: &'static str) {
                match key {
                    $(stringify!($field) => self.$field = v,)*
                    _ => {}
                }
            }

            /// The table for `lang`.
            pub fn get(lang: &$crate::i18n::Lang) -> &'static $name {
                use std::collections::HashMap;
                use std::sync::{Mutex, OnceLock};
                match lang {
                    $crate::i18n::Lang::Vi => &Self::VI,
                    $crate::i18n::Lang::En => &Self::EN,
                    $crate::i18n::Lang::Custom(code) => {
                        static CACHE: OnceLock<Mutex<HashMap<String, &'static $name>>> = OnceLock::new();
                        let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
                        if let Some(t) = cache.get(code) {
                            return t;
                        }
                        let pack = $crate::i18n::pack(code);
                        let mut table = if pack.base_vi() { Self::VI } else { Self::EN };
                        for (k, _) in Self::KEYS {
                            let full = if $prefix.is_empty() { k.to_string() } else { format!("{}.{}", $prefix, k) };
                            if let Some(v) = pack.get(&full) {
                                table.set_field(k, v);
                            }
                        }
                        let leaked: &'static $name = Box::leak(Box::new(table));
                        cache.insert(code.clone(), leaked);
                        leaked
                    }
                }
            }
        }
    };
}

tr_table! {
    pub struct Tr ("") {
        new_chat: "Chat mới", "New chat";
        chats: "Trò chuyện", "Chats";
        recent_chats: "Gần đây", "Recent";
        temp_chat: "Chat tạm", "Temporary chat";
        temp_chat_banner: "Chat tạm: không lưu lại, luôn ở chế độ giới hạn.", "Temporary chat: not saved, always restricted.";
        search: "Tìm chat…", "Search chats…";
        search_messages: "Kết quả khác", "More results";
        pinned: "Đã ghim", "Pinned";
        recent: "Gần đây", "Recent";
        group_today: "Hôm nay", "Today";
        group_yesterday: "Hôm qua", "Yesterday";
        group_week: "7 ngày qua", "Previous 7 days";
        group_older: "Cũ hơn", "Older";
        channels: "Kênh chat", "Channels";
        pin: "Ghim", "Pin";
        unpin: "Bỏ ghim", "Unpin";
        rename: "Đổi tên", "Rename";
        archive: "Lưu trữ", "Archive";
        unarchive: "Bỏ lưu trữ", "Unarchive";
        delete: "Xoá", "Delete";
        delete_confirm: "Xoá chat này? Không thể hoàn tác.", "Delete this chat? This cannot be undone.";
        cancel: "Huỷ", "Cancel";
        save: "Lưu", "Save";
        saved: "Đã lưu", "Saved";
        close: "Đóng", "Close";
        settings: "Cài đặt", "Settings";
        send: "Gửi", "Send";
        stop: "Dừng", "Stop";
        attach: "Đính kèm", "Attach";
        paste_failed: "Không dán được ảnh", "Could not paste the picture";
        compose_hint: "Gõ / để xem lệnh, kéo thả hoặc dán (Ctrl+V) ảnh, file để đính kèm", "Type / for commands, drop or paste (Ctrl+V) pictures and files to attach";
        compose_hint_plan: "Mô tả việc cần làm: PUNI lập kế hoạch trước, chưa sửa gì", "Describe the work: PUNI plans first and changes nothing yet";
        compose_hint_answer: "Gõ câu trả lời của bạn, hoặc chọn ở trên", "Type your answer, or pick one above";
        compose_hint_decide: "Gõ điều cần đổi trong kế hoạch, hoặc \"ok\" để bắt đầu", "Type what should be different, or \"ok\" to start";
        plan_mode: "Lập kế hoạch", "Plan";
        plan_mode_tip: "Lập kế hoạch trước: PUNI chỉ xem và hỏi, chưa sửa gì, rồi đưa kế hoạch cho bạn duyệt", "Plan first: PUNI only looks and asks, changes nothing, then shows you a plan to accept";
        asks_first: "Hỏi trước khi sửa", "Asks first";
        asks_first_tip: "Chat này hỏi bạn trước mỗi thay đổi. Bấm để tắt.", "This chat asks you before each change. Click to turn it off.";
        workspace: "Thư mục làm việc", "Working folder";
        choose_folder: "Chọn thư mục…", "Choose folder…";
        restricted: "Giới hạn", "Restricted";
        full_access: "Toàn quyền", "Full access";
        restricted_help: "Giới hạn: agent chỉ đọc/ghi trong thư mục làm việc và thư mục tạm. Lệnh được xét theo các đường dẫn ghi trong lệnh, kể cả tệp mà chương trình viết ngay trong lệnh (python -c, node -e) nêu tên; script tự làm gì khi chạy thì PUNI không biết trước.", "Restricted: the agent only reads and writes inside the working folder and the temp folder. Commands are judged by the paths written in them, and by the files that a program inside the command (python -c, node -e) names; what a script does by itself when it runs cannot be known beforehand.";
        model: "Model", "Model";
        default_model: "Mặc định", "Default";
        thinking: "Suy luận", "Thinking";
        effort_tip: "Model suy nghĩ kỹ đến đâu trong chat này. Tự chọn: theo cài đặt của model.", "How hard the model thinks in this chat. Auto: the model's own setting.";
        effort_menu_title: "Mức suy luận cho chat này", "Thinking effort for this chat";
        effort_auto_of: "Tự chọn (theo model: {e})", "Auto (model's setting: {e})";
        effort_model_default: "mặc định", "default";
        effort_next_turn: "Áp dụng từ tin nhắn sau", "Applies from your next message";
        working: "Đang làm việc…", "Working…";
        empty_hint: "Hỏi bất cứ điều gì, kéo thả file vào đây, hoặc gõ / để xem lệnh.", "Ask anything, drop files here, or type / for commands.";
        error: "Lỗi", "Error";
        open_settings: "Mở cài đặt", "Open settings";
        tray_open: "Mở PUNI", "Open PUNI";
        tray_new_chat: "Chat mới", "New chat";
        tray_mascot: "Hiện linh vật PUNI", "Show PUNI mascot";
        tray_autostart: "Chạy khi khởi động Windows", "Start with Windows";
        tray_quit: "Thoát", "Quit";
        tray_notice: "PUNI vẫn chạy ở khay hệ thống. Nhấp đúp biểu tượng để mở lại; chọn Thoát trong menu để tắt hẳn.", "PUNI is still running in the system tray. Double-click the icon to open it; choose Quit in its menu to exit.";
        general: "Chung", "General";
        models: "Model", "Models";
        providers: "Nhà cung cấp", "Providers";
        language: "Ngôn ngữ", "Language";
        theme: "Giao diện", "Theme";
        theme_system: "Theo hệ thống", "System";
        theme_light: "Sáng", "Light";
        theme_dark: "Tối", "Dark";
        theme_preset: "Bộ giao diện", "Theme preset";
        theme_preset_help: "Chọn giao diện có sẵn hoặc gõ /theme trong chat để nhờ AI tự thiết kế màu sắc, cỡ chữ và hình nền.", "Pick a preset, or type /theme in chat to let AI design custom colors, font size and wallpaper.";
        theme_custom_badge: "tự tạo", "custom";
        theme_reset: "Đặt lại mặc định", "Reset to default";
        theme_delete: "Xoá", "Delete";
        text_size: "Cỡ chữ", "Text size";
        show_reasoning: "Hiện phần suy luận của model", "Show the model's reasoning";
        startup_section: "Khởi động", "Startup";
        autostart: "Chạy khi khởi động Windows", "Start with Windows";
        autostart_help: "Tự mở ẩn ở khay hệ thống khi đăng nhập, để kênh chat và lịch hẹn vẫn chạy.", "Opens hidden in the system tray when you sign in, so channels and schedules keep running.";
        memory_section: "Trí nhớ", "Memory";
        memory_review: "Tự ghi nhớ từ các cuộc trò chuyện", "Learn from conversations";
        memory_review_help: "Khi một cuộc trò chuyện đã yên vài phút, PUNI xem lại những gì bạn nói về mình và cách bạn muốn được giúp, rồi ghi lại điều đáng nhớ. Mỗi điều đều được báo ngay trong chat. Gõ /memory để xem tất cả, /memory undo để bỏ lần ghi gần nhất.", "When a chat has been quiet for a few minutes, PUNI looks at what you said about yourself and how you want things done, and keeps what matters. Every entry is announced in the chat. Type /memory to see them all, /memory undo to take back the last one.";
        memory_dream: "Gom nhật ký vào trí nhớ (Dream)", "Work the journal into memory (Dream)";
        memory_dream_help: "Đọc bản ghi của những cuộc trò chuyện đã đóng hoặc đã rút gọn, bổ sung điều còn thiếu và gộp những điều trùng nhau. Gõ /dream để chạy ngay.", "Reads the records of chats that were closed or shortened, adds what is missing and merges what is said twice. Type /dream to run it now.";
        memory_dream_every: "Chạy cách nhau (giờ)", "Hours between runs";
        default_workspace: "Thư mục làm việc mặc định", "Default working folder";
        default_workspace_help: "Chat mới sẽ làm việc trong thư mục này, ví dụ thư mục dự án của bạn. Để trống thì dùng thư mục riêng của PUNI.", "New chats work in this folder, your project for example. Leave it empty to use PUNI's own folder.";
        default_workspace_gone: "Không thấy thư mục {x}. Chọn thư mục khác, hoặc để trống ô này.", "There is no folder {x}. Choose another one, or leave the field empty.";
        own_folder: "Thư mục riêng của PUNI", "PUNI's own folder";
        own_folder_help: "PUNI giữ trí nhớ, skill, lịch và kế hoạch ở đây. Đổi thư mục làm việc ở trên không đụng tới chúng.", "PUNI keeps its memory, skills, schedules and plans here. Changing the working folder above does not touch them.";
        restrict_default: "Chat mới mặc định ở chế độ giới hạn", "New chats start restricted";
        shell_enabled: "Cho phép agent chạy lệnh shell", "Let the agent run shell commands";
        provider: "Nhà cung cấp", "Provider";
        auto: "Tự chọn", "Automatic";
        auto_limit: "Tự động", "Automatic";
        auto_limit_tip: "Dùng giới hạn của chính model. Tắt để tự đặt con số.", "Use the model's own limit. Turn it off to set a number yourself.";
        model_name: "Tên model", "Model name";
        max_tokens: "Token tối đa mỗi câu trả lời", "Max tokens per reply";
        context_window: "Cửa sổ ngữ cảnh (token)", "Context window (tokens)";
        temperature: "Temperature", "Temperature";
        temperature_own: "Khi suy luận luôn là 1.0, theo khuyến nghị của DeepSeek; số trên dùng khi tắt suy luận.", "Always 1.0 while it thinks, as DeepSeek recommends; the figure above counts with thinking off.";
        reasoning_effort: "Mức suy luận", "Reasoning effort";
        presets: "Preset model", "Model presets";
        preset_name: "Tên preset", "Preset name";
        add_preset: "Thêm preset", "Add preset";
        remove: "Xoá", "Remove";
        active_preset: "Preset đang dùng", "Active preset";
        utility_model: "Model cho việc nhỏ", "Model for small jobs";
        utility_model_same: "Cùng model với chat", "Same as the chat";
        utility_model_help: "Đặt tên chat và chọn điều đáng nhớ. Một model rẻ và nhanh là đủ.", "Names chats and picks what to remember. A cheap, fast model is enough.";
        api_key: "API key", "API key";
        api_base: "API base URL", "API base URL";
        api_base_hint: "Để trống để dùng địa chỉ mặc định", "Leave empty for the default address";
        api_base_needed: "Địa chỉ của máy chủ, ví dụ https://…/v1", "The server's address, e.g. https://…/v1";
        address_first: "Nhập địa chỉ trước", "Enter the address first";
        address_first_key: "Key chỉ được gửi tới địa chỉ bạn nhập. Nếu key là của OpenAI thì địa chỉ là https://api.openai.com/v1 (đến bản 0.7.2, ô trống được hiểu là địa chỉ này).", "The key is only sent to the address you enter. If it comes from OpenAI, the address is https://api.openai.com/v1 (up to 0.7.2 an empty field meant that).";
        configured: "đã cấu hình", "configured";
        not_configured: "chưa cấu hình", "not configured";
        data_folder: "Thư mục dữ liệu", "Data folder";
        open_folder: "Mở thư mục", "Open folder";
        tokens: "token", "tokens";
        read_only_channel: "Chat từ kênh ngoài: chỉ xem, trả lời qua kênh đó.", "Chat from an external channel: view only; reply through that channel.";
        drop_files: "Thả file để đính kèm", "Drop files to attach";
        queued: "Sẽ đến với PUNI trước bước tiếp theo", "Reaches PUNI before its next step";
        goal: "Mục tiêu", "Goal";
        cancel_goal: "Hủy mục tiêu", "Cancel goal";
        goal_blocked: "đang dừng", "paused";
        interrupted: "Lượt trả lời trước bị gián đoạn (ứng dụng đã đóng hoặc lỗi).", "The previous reply was interrupted (the app closed or failed).";
        resume: "Tiếp tục", "Continue";
        edit_resend: "Sửa và gửi lại", "Edit and resend";
        edit_bar: "Đang sửa một tin nhắn cũ. Khi bạn gửi, tin này thay cho tin cũ, và mọi thứ sau tin cũ sẽ bị xoá.", "You are editing an older message. When you send it, it replaces that one, and everything after it is removed.";
        edit_busy: "PUNI đang làm việc trong chat này nên tin chưa được gửi. Chưa có gì bị xoá; đợi xong rồi gửi lại nhé.", "PUNI is at work in this chat, so this was not sent. Nothing was removed; send it again once the work is done.";
        edit_gone: "Tin cũ không còn trong chat này nữa nên không có gì bị thay. Chữ của bạn vẫn còn ở dưới; bấm gửi thì nó thành một tin mới.", "The older message is no longer in this chat, so nothing was replaced. Your words are still below; send them to make a new message.";
        edit_failed: "Chưa gửi được vì PUNI không ghi được dữ liệu trên máy. Tin cũ vẫn còn nguyên; bạn thử gửi lại nhé.", "Not sent: PUNI could not write its data on this computer. The older message is untouched; try sending again.";
        edit_files_gone: "File không còn trên máy nên không đính kèm lại được: {x}", "No longer on this computer, so not attached again: {x}";
        fork_here: "Tách cuộc trò chuyện từ đây", "Fork chat from here";
        copy: "Sao chép", "Copy";
        notification: "Tin mới từ PUNI", "New message from PUNI";
        greeting: "Hôm nay mình làm gì nhỉ?", "What should we work on today?";
        sug_pdf: "Tóm tắt một file PDF giúp mình", "Summarize a PDF for me";
        sug_cleanup: "Dọn thư mục Downloads, gom file theo loại", "Tidy my Downloads folder by file type";
        sug_news: "Tìm tin công nghệ nổi bật hôm nay", "Find today's top tech news";
        sug_remind: "Mỗi sáng 8 giờ nhắc mình xem lịch", "Remind me to check my calendar at 8 every morning";
        local: "Cục bộ", "Local";
        choose_model: "Chọn model", "Choose model";
        gw_cookie: "Cookie", "Cookie";
        gw_import: "Nhập từ file…", "Import from file…";
        gw_import_help: "Chọn file .txt có dòng Cookie, file cookies.txt (Netscape) hoặc file .json xuất từ tiện ích cookie của trình duyệt. Cookie được lưu ngay.", "Pick a .txt with the Cookie line, a cookies.txt (Netscape) or a .json exported by a browser cookie extension. The cookies are saved at once.";
        gw_import_filter: "File cookie", "Cookie files";
        gw_imported: "Đã nhập {n} cookie của Google và lưu.", "Imported {n} Google cookies and saved.";
        gw_import_failed: "Không đọc được cookie: {e}", "Could not read cookies: {e}";
        gw_account: "Tài khoản Google", "Google account";
        gw_account_hint: "trống, hoặc N trong /u/N/", "empty, or N in /u/N/";
        gw_help: "Dán vào ô trên hoặc bấm Nhập từ file. Lấy cookie: mở gemini.google.com và đăng nhập → F12 → Network → tải lại trang → chọn một request batchexecute → sao chép cả dòng Cookie trong Request Headers và dán vào đây (chỉ __Secure-1PSID cũng được). Nếu địa chỉ có /u/2/ thì điền 2 vào Tài khoản Google. PUNI tự làm mới cookie và lấy danh sách model của tài khoản.", "Paste it above or use Import from file. To get the cookies: open gemini.google.com and sign in → F12 → Network → reload → pick a batchexecute request → copy its whole Cookie request header and paste it here (just __Secure-1PSID also works). If the address has /u/2/, put 2 in Google account. PUNI keeps the cookies fresh and reads the account's models.";
        gw_warning: "Không chính thức: dùng cookie của trình duyệt thay cho API key và có thể không đúng điều khoản của Google. Cookie cho phép vào tài khoản Google của bạn, đừng chia sẻ.", "Unofficial: uses your browser cookies instead of an API key and may not follow Google's terms. The cookie gives access to your Google account; keep it private.";
        model_list_pick: "Chọn trong {n} model", "Pick from {n} models";
        model_list_search: "Tìm model…", "Search models…";
        model_list_loading: "Đang lấy danh sách model…", "Loading models…";
        model_list_empty: "Nhà cung cấp không trả về model nào", "The provider listed no models";
        model_list_failed: "Không lấy được danh sách model: {e}", "Could not list models: {e}";
        model_list_needs_key: "Nhập API key cho nhà cung cấp này ở mục Nhà cung cấp để tự lấy danh sách model.", "Add an API key for this provider under Providers to list its models.";
        collapse_sidebar: "Thu gọn thanh bên", "Collapse sidebar";
        expand_sidebar: "Mở thanh bên", "Show sidebar";
        toggle_theme: "Đổi giao diện sáng/tối", "Switch light/dark theme";
        archived_chats: "Chat đã lưu trữ", "Archived chats";
        image_input: "Hỗ trợ ảnh", "Images";
        image_input_help: "Model đọc được ảnh (tắt: ảnh đính kèm thành một ghi chú)", "The model can read pictures (off: attached pictures become a note)";
        models_section: "Model", "Models";
        models_section_help: "Chat dùng model chính, trừ khi bạn chọn model khác ở ô dưới khung soạn tin. Thêm và chỉnh model trong từng nhà cung cấp bên dưới.", "Chats run on the main model unless you pick another under the composer. Add and tune models in each provider below.";
        main_model: "Model chính", "Main model";
        main_badge: "Model chính", "Main model";
        set_main: "Đặt làm model chính", "Make it the main model";
        add_model: "Thêm model", "Add model";
        model_id_hint: "ID model, vd. gpt-5-mini", "Model id, e.g. gpt-5-mini";
        provider_models_help: "Hiện trong ô chọn model của chat. Chỉnh cho hợp từng model: độ dài trả lời, cửa sổ ngữ cảnh, temperature, mức suy luận, ảnh.", "Shown in the chat's model menu. Fit each model: answer length, context window, temperature, thinking, pictures.";
        provider_no_models: "Chưa có model nào. Bấm chọn trong danh sách (được nhiều model), hoặc gõ tên model rồi bấm Thêm model.", "No models yet. Pick from the list (as many as you like), or type a model id and press Add model.";
        models_count: "{n} model", "{n} models";
        not_set_up: "Chưa cấu hình", "Not set up";
        local_first: "Không cần nhập gì nếu {name} chạy trên máy này ở {url}: mở {name}, thêm một model bên dưới rồi bấm Lưu.", "Nothing to enter if {name} runs on this PC at {url}: start {name}, add a model below, then save.";
        model_add_hint: "Thêm model này và dùng ngay", "Add this model and use it";
        model_none_found: "Không tìm thấy model nào", "No model found";
        model_none_yet: "Chưa có model nào. Thêm model trong Cài đặt → Nhà cung cấp.", "No models yet. Add one in Settings → Providers.";
        manage_models: "Quản lý model và nhà cung cấp…", "Manage models and providers…";
        proxy: "Proxy mạng", "Network proxy";
        proxy_help: "Chỉ dùng cho nhà cung cấp bật \"Dùng proxy\". Hỗ trợ http, https, socks5.", "Used only by providers with \"Use proxy\" on. Supports http, https and socks5.";
        oauth_unsupported: "Đăng nhập xAI Grok chưa được hỗ trợ.", "Signing in to xAI Grok is not supported yet.";
        signed_in: "Đã đăng nhập", "Signed in";
        not_signed_in: "Chưa đăng nhập", "Not signed in";
        sign_in: "Đăng nhập", "Sign in";
        sign_out: "Đăng xuất", "Sign out";
        signing_in: "Đang mở trình duyệt để đăng nhập…", "Opening the browser to sign in…";
        enter_code: "Mở {url} và nhập mã {code}", "Open {url} and enter the code {code}";
        oauth_model_hint: "Đăng nhập xong, thêm model của nhà cung cấp này ở mục Model ngay bên dưới.", "Once signed in, add this provider's models under Models right below.";
        bedrock_key: "Bedrock API key (tuỳ chọn)", "Bedrock API key (optional)";
        region: "Vùng AWS", "AWS region";
        aws_profile: "AWS profile", "AWS profile";
        use_proxy: "Dùng proxy mạng", "Use the network proxy";
        advanced: "Nâng cao", "Advanced";
        api_format: "Kiểu API", "API format";
        thinking_style: "Kiểu bật suy luận", "Thinking switch";
        search_providers: "Tìm nhà cung cấp…", "Search providers…";
        combos: "Combo model", "Model combos";
        combos_help: "Ghép nhiều model thành một nhóm rồi chọn combo trong chat như chọn một model. PUNI dùng model đứng đầu; model nào lỗi, hết hạn mức hay bị giới hạn thì tự chuyển sang model kế tiếp, và dùng lại khi nó chạy được.", "Put several models together and pick the combo in a chat like a model. PUNI uses the first one; when a model fails, runs out of allowance or is rate limited, the next one takes over, and it is used again once it works.";
        add_combo: "Tạo combo", "Make a combo";
        remove_combo: "Xoá combo", "Remove the combo";
        combo_name: "Tên combo (để trống cũng được)", "Name of the combo (may stay empty)";
        combo_add_model: "Thêm model vào combo", "Add models to the combo";
        combo_up: "Đưa lên trước", "Move up";
        combo_down: "Đưa xuống sau", "Move down";
        combo_drop: "Bỏ khỏi combo", "Take out of the combo";
        combo_needs_model: "Hãy thêm ít nhất một model ở các mục bên dưới trước đã.", "Add at least one model in the sections below first.";
        combo_only_one: "Combo mới có một model. Thêm model nữa để có cái chạy thay khi lỗi.", "There is only one model yet. Add another one that can take over.";
        own_apis: "API của bạn (Custom)", "Your own APIs (Custom)";
        own_apis_help: "Mỗi API có link, key và model riêng, thêm bao nhiêu cũng được. Trong chat bạn chỉ cần chọn model, PUNI tự dùng đúng link và key của model đó.", "Each API has its own address, key and models, and there may be as many as you like. In a chat you only pick the model: PUNI uses the address and key that belong to it.";
        add_api: "Thêm API", "Add an API";
        remove_api: "Xoá API này", "Remove this API";
        api_link: "Link (API base)", "Address (API base)";
        endpoint_label: "Tên", "Name";
        api_link_first: "Nhập link của API, ví dụ https://api.example.com/v1", "Enter the address of the API, e.g. https://api.example.com/v1";
        api_name_taken: "Tên này đã có. Hãy đặt tên khác hoặc để trống.", "That name is taken. Use another one or leave it empty.";
        transcription_only: "chỉ chuyển giọng nói", "transcription only";
        endpoint_name: "Để trống: PUNI tự đặt theo link", "Leave empty: PUNI names it after the address";
        add: "Thêm", "Add";
        mcp: "MCP", "MCP";
        plugins_tab: "Plugin", "Plugins";
        api_tab: "Máy chủ API", "API server";
        api_enable: "Bật máy chủ API cục bộ (OpenAI · Claude · Gemini)", "Run the local API server (OpenAI · Claude · Gemini)";
        api_running: "Đang chạy tại {addr}", "Running at {addr}";
        api_stopped: "Đang tắt", "Stopped";
        api_failed: "Không chạy được: {e}", "Could not start: {e}";
        api_copy: "Sao chép", "Copy";
        api_need_cookie: "Chưa có cookie Gemini Web: nhập ở Nhà cung cấp → Gemini Web trước.", "No Gemini Web cookie yet: add it under Providers → Gemini Web first.";
        api_host: "Địa chỉ", "Host";
        api_port: "Cổng", "Port";
        api_key_label: "Khoá API", "API key";
        api_key_hint: "Để trống: không cần khoá", "Empty: no key needed";
        api_admin_key: "Khoá admin", "Admin key";
        api_admin_hint: "Để trống: tắt /admin/cookies", "Empty: /admin/cookies is off";
        api_generate: "Tạo khoá", "Generate";
        api_rate: "Giới hạn yêu cầu / phút", "Requests per minute";
        api_rate_hint: "0 = không giới hạn", "0 = no limit";
        api_video_timeout: "Chờ video tối đa (phút)", "Video timeout (minutes)";
        api_endpoints: "Điểm truy cập", "Endpoints";
        api_lan_warning: "Địa chỉ này mở máy chủ cho máy khác trong mạng, mà máy chủ dùng tài khoản Google của bạn: hãy đặt khoá API.", "This address opens the server to other machines, and it uses your Google account: set an API key.";
        api_help: "Máy chủ dùng tài khoản Gemini Web ở mục Nhà cung cấp. Thêm hậu tố -canvas hoặc -music vào tên model để dùng Canvas hoặc tạo nhạc; ảnh, video và deep research có route riêng. Khoá API được nhận qua Authorization: Bearer, x-api-key, x-goog-api-key hoặc ?key=.", "The server uses the Gemini Web account from Providers. Add -canvas or -music to a model name for Canvas or music; images, video and deep research have their own routes. The API key is read from Authorization: Bearer, x-api-key, x-goog-api-key or ?key=.";
        mcp_servers: "Máy chủ MCP", "MCP servers";
        mcp_summary: "{connected}/{total} đã kết nối · {tools} công cụ", "{connected}/{total} connected · {tools} tools";
        status_connected: "đã kết nối", "connected";
        status_connecting: "đang kết nối…", "connecting…";
        status_failed: "lỗi", "failed";
        status_auth: "cần đăng nhập", "sign-in required";
        status_disabled: "đã tắt", "disabled";
        reload: "Tải lại", "Reload";
        reconnect: "Kết nối lại", "Reconnect";
        enable: "Bật", "Enable";
        disable: "Tắt", "Disable";
        tools: "Công cụ", "Tools";
        tools_count: "{n} công cụ", "{n} tools";
        from_plugin: "Từ plugin {name}", "From plugin {name}";
        tool_timeout: "Thời gian chờ (giây)", "Tool timeout (s)";
        enabled_tools: "Công cụ được bật", "Enabled tools";
        enabled_tools_help: "* = tất cả. Ghi tên gốc hoặc tên mcp_…, cách nhau bằng dấu phẩy. Resource và prompt chỉ được thêm khi để *.", "* = all. Raw or mcp_… names, separated by commas. Resources and prompts are only added with *.";
        apply: "Áp dụng", "Apply";
        edit_json: "Sửa JSON", "Edit JSON";
        add_server: "Thêm máy chủ", "Add a server";
        search_presets: "Tìm trong {n} máy chủ có sẵn…", "Search {n} ready-made servers…";
        all_categories: "Tất cả nhóm", "All categories";
        more_presets: "Còn {n} máy chủ nữa — gõ để tìm.", "{n} more — type to search.";
        requires: "Cần: {x}", "Requires: {x}";
        docs: "Tài liệu", "Docs";
        custom_server: "Máy chủ tuỳ chỉnh", "Custom server";
        server_name: "Tên", "Name";
        transport: "Kiểu kết nối", "Transport";
        command: "Lệnh", "Command";
        args_hint: "Tham số (mỗi dòng một)", "Arguments (one per line)";
        env_hint: "Biến môi trường (KEY=VALUE)", "Environment (KEY=VALUE)";
        headers_hint: "Header (Tên: giá trị)", "Headers (Name: value)";
        name_taken: "Tên này đã có.", "That name is already used.";
        import_json: "Nhập JSON", "Import JSON";
        import_hint: "Dán {\"mcpServers\": {…}} từ Claude Desktop, Cursor…", "Paste {\"mcpServers\": {…}} from Claude Desktop, Cursor…";
        import_cursor: "Nhập từ Cursor", "Import from Cursor";
        imported: "Đã nhập {n} máy chủ.", "Imported {n} server(s).";
        no_servers: "Chưa có máy chủ MCP nào.", "No MCP servers yet.";
        plugins_help: "Plugin nằm trong {path}. Plugin chỉ chạy sau khi bạn bật; nếu chương trình hoặc phần hướng dẫn trong plugin thay đổi, nó sẽ tự tắt cho tới khi bạn bật lại. Nhật ký và dữ liệu plugin tự ghi thì không tính.", "Plugins live in {path}. A plugin runs only after you enable it; if its programs or instructions change, it is turned off until you enable it again. Logs and data it writes itself do not count.";
        no_plugins: "Chưa có plugin nào.", "No plugins installed.";
        skills: "Skill", "Skills";
        permissions: "Quyền", "Permissions";
        mcp_sign_in_hint: "Máy chủ này cần đăng nhập. Bấm Đăng nhập để cấp quyền trong trình duyệt.", "This server needs you to sign in. Click Sign in to authorize it in your browser.";
        channels_help: "Trò chuyện với PUNI qua Telegram, Discord, Slack… Người lạ nhắn riêng cho bot sẽ nhận một mã ghép đôi; duyệt mã ở mục Ghép đôi bên dưới (hoặc thêm id của họ vào allowFrom, * cho mọi người).", "Talk to PUNI from Telegram, Discord, Slack… Strangers who message the bot directly get a pairing code; approve it under Pairing below (or add their id to allowFrom, * for everyone).";
        send_progress: "Gửi chữ model viết trước khi gọi tool", "Send text the model writes before calling tools";
        send_tool_hints: "Gửi dòng tóm tắt mỗi lần gọi tool", "Send a line for each tool call";
        pairing: "Ghép đôi", "Pairing";
        pairing_help: "Mã hết hạn sau 10 phút, mã gửi qua email sau 7 ngày. Người đã duyệt có thể nhắn cho bot từ mọi chat riêng trên kênh đó. Họ cũng hỏi được PUNI về những gì nó nhớ và về các chat khác của bạn.", "Codes expire after 10 minutes, those sent by email after 7 days. Approved people can message the bot from any direct chat on that channel. They can also ask PUNI about what it remembers and about your other chats.";
        no_pending: "Không có yêu cầu nào đang chờ.", "No pending requests.";
        pairing_expired: "Mã {code} đã hết hạn nên {sender} ({channel}) chưa được duyệt. Khi người đó nhắn lại, PUNI sẽ gửi mã mới và hỏi bạn lần nữa.", "The code {code} has expired, so {sender} ({channel}) was not approved. When they write again, PUNI sends them a new code and asks you again.";
        approve: "Duyệt", "Approve";
        deny: "Từ chối", "Deny";
        approved: "Đã duyệt", "Approved";
        revoke: "Thu hồi", "Revoke";
        ch_running: "đang chạy", "running";
        ch_starting: "đang kết nối…", "connecting…";
        ch_failed: "lỗi", "failed";
        ch_stopped: "đã tắt", "off";
        ch_unsupported: "bản này chưa hỗ trợ", "not supported in this build";
        ch_missing: "Còn thiếu: {x}", "Missing: {x}";
        save_apply: "Lưu và áp dụng", "Save and apply";
        check: "Kiểm tra", "Check";
        checking: "Đang kiểm tra…", "Checking…";
        check_ok: "Kết nối được", "Works";
        ch_sign_in: "Đăng nhập / quét mã", "Sign in / scan";
        ch_open_link: "Mở liên kết", "Open link";
        ch_submit: "Gửi", "Submit";
        open_file: "Mở", "Open";
        activity_steps: "Đã chạy {n} bước", "Ran {n} steps";
        activity_failed: "{n} lỗi", "{n} failed";
        activity_stopped: "quy tắc chặn {n}", "rules stopped {n}";
        activity_all_stopped: "Quy tắc đã chặn {n} bước", "Your rules stopped {n} steps";
        prev_prompt: "Prompt trước", "Previous prompt";
        next_prompt: "Prompt sau", "Next prompt";
        prompts: "Các prompt", "Prompts";
        subagents: "Trợ lý phụ:", "Subagents:";
        tasks: "Việc", "Tasks";
        coding_tab: "Lập trình", "Coding";
        chatgpt_plan_help: "Dùng gói ChatGPT của bạn qua \"Sign in with ChatGPT\", cách OpenAI cho phép ứng dụng khác dùng gói. Mức dùng chung với các ứng dụng khác của gói.", "Use your ChatGPT plan through Sign in with ChatGPT, OpenAI's supported way for other apps to use it. Usage counts toward your plan's limits.";
        chatgpt_continue: "Tiếp tục với ChatGPT", "Continue with ChatGPT";
        chatgpt_using_plan: "Đang dùng gói ChatGPT", "Using ChatGPT plan";
        chatgpt_manage_usage: "Quản lý mức dùng", "Manage usage";
        aizen_pair: "Ghép với Aizen", "Pair with Aizen";
        codex_device: "Dùng mã thiết bị", "Use a device code";
        codex_device_hint: "Đăng nhập trên thiết bị khác bằng mã (cần bật trong ChatGPT → Settings → Security)", "Sign in on another device with a code (turn it on in ChatGPT → Settings → Security)";
        signed_out: "Đã đăng xuất.", "Signed out.";
        settings_coding_sub: "Hướng dẫn dự án, kiểm tra sau khi sửa code và các CLI lập trình đã cài", "Project instructions, checks after edits and installed coding CLIs";
        coding_features: "Tính năng lập trình", "Coding features";
        coding_features_help: "Dùng khi thư mục làm việc là một dự án code.", "Used when the working folder is a code project.";
        coding_instructions: "Đọc AGENTS.md, CLAUDE.md, GEMINI.md và các file quy tắc (.claude/rules, .cursor/rules…) của dự án", "Read the project's AGENTS.md, CLAUDE.md, GEMINI.md and rule files (.claude/rules, .cursor/rules …)";
        coding_verify: "Kiểm tra code sau khi sửa (cargo check, tsc, go build…) trước khi trả lời xong", "Check the code after edits (cargo check, tsc, go build …) before finishing";
        coding_verify_cmd: "Lệnh kiểm tra", "Check command";
        coding_verify_cmd_hint: "để trống: tự nhận diện", "empty: detected";
        coding_verify_rounds: "Số lượt sửa", "Fix rounds";
        coding_verify_timeout: "Thời gian tối đa", "Time limit";
        coding_verify_tests: "Chạy cả các test của file vừa sửa (tối đa 3 phút)", "Also run the tests that belong to the edited files (3 minutes at most)";
        coding_check_edits: "Xem lại file ngay sau mỗi lần sửa, báo liền nếu hỏng cú pháp (JSON, Python, JavaScript, PowerShell…)", "Look at a file right after each edit and say at once when its syntax is broken (JSON, Python, JavaScript, PowerShell …)";
        coding_double_check: "Sau việc lớn, tự đối chiếu lại với yêu cầu trước khi kết thúc", "After larger work, compare the result with the request before finishing";
        coding_approval: "Hỏi trước khi làm", "Ask before acting";
        coding_approval_auto: "Tự chạy", "Automatic";
        coding_approval_smart: "Thông minh", "Smart";
        coding_approval_ask: "Luôn hỏi", "Always";
        coding_approval_help_auto: "Không hỏi, trừ những gì không lấy lại được: git reset --hard, xoá thư mục mã nguồn, sửa cài đặt của PUNI…", "No questions, except for what cannot be undone: git reset --hard, deleting source folders, PUNI's own settings …";
        coding_approval_help_smart: "Lệnh chỉ xem (git status, ls, cargo check…) và sửa file tự chạy. Lệnh khác, CLI lập trình và công cụ MCP có thay đổi gì đó thì hỏi. Tạo hay sửa tác vụ theo lịch và nhắn sang chat khác cũng hỏi, vì ở đó PUNI tự làm mà không hỏi lại.", "Commands that only look (git status, ls, cargo check …) and file edits run. Other commands, coding CLIs and MCP tools that change something ask. Making or changing a scheduled task and writing to another chat ask, too, since PUNI works there without asking.";
        coding_approval_help_ask: "Hỏi trước mọi lệnh, mọi lần sửa file, CLI lập trình và công cụ MCP. Tạo hay sửa tác vụ theo lịch và nhắn sang chat khác cũng hỏi, vì ở đó PUNI tự làm mà không hỏi lại.", "Every command, file edit, coding CLI and MCP tool asks. Making or changing a scheduled task and writing to another chat ask, too, since PUNI works there without asking.";
        coding_approval_help: "\"Luôn cho phép\" khi được hỏi chỉ áp dụng cho loại lệnh đó (ví dụ cargo test) trong chat đó. Kênh chat và việc theo lịch không có ai để hỏi: chúng tự chạy, còn việc không lấy lại được thì bị từ chối. Câu hỏi 10 phút không ai trả lời thì coi như không cho phép, và PUNI không hỏi nữa cho tới khi bạn nhắn tiếp.", "\"Always allow\" covers only that kind of command (cargo test, say) in that chat. Channel chats and scheduled work have nobody to ask: they run by themselves, and what cannot be undone is refused there. A question nobody answers for 10 minutes counts as a no, and PUNI asks nothing more until you write again.";
        coding_lsp: "Tool lsp: định nghĩa, tham chiếu, lỗi biên dịch qua rust-analyzer, pyright, typescript-language-server, gopls, clangd (nếu đã cài)", "lsp tool: definitions, references, compiler errors through rust-analyzer, pyright, typescript-language-server, gopls, clangd (when installed)";
        coding_checkpoints: "Lưu bản cũ của file trước khi agent sửa (/rewind để quay lại)", "Keep the old version of files before the agent edits them (/rewind to go back)";
        approval_title: "PUNI muốn làm việc này:", "PUNI wants to do this:";
        approval_allow: "Cho phép", "Allow";
        approval_allow_chat: "Luôn cho phép {x} trong chat này", "Always allow {x} in this chat";
        approval_deny: "Không, bảo PUNI cách khác", "No, tell PUNI another way";
        approval_deny_tip: "Từ chối việc này; điều bạn gõ tiếp theo đến với PUNI trước bước kế tiếp", "Refuse this; what you type next reaches PUNI before its next step";
        compose_hint_guide: "Bảo PUNI nên làm gì thay vào đó…", "Tell PUNI what to do instead…";
        approval_title_exec: "PUNI muốn chạy lệnh này", "PUNI wants to run this command";
        approval_title_files: "PUNI muốn sửa file này", "PUNI wants to change this file";
        approval_title_agent: "PUNI muốn giao việc này cho {x}", "PUNI wants to hand this to {x}";
        approval_title_mcp: "PUNI muốn dùng công cụ MCP này", "PUNI wants to use this MCP tool";
        approval_folder: "Trong thư mục {x}", "In the folder {x}";
        approval_why: "Cẩn thận: việc này sẽ {x}.", "Careful: this {x}.";
        approval_more: "Còn {n} việc khác đang chờ", "{n} more waiting";
        ask_title: "PUNI hỏi bạn", "PUNI asks you";
        ask_step: "Câu {n}/{all}", "{n} of {all}";
        ask_several: "Có thể chọn nhiều mục", "You can pick several";
        ask_recommended: "Nên chọn", "Recommended";
        ask_own_words: "Câu trả lời khác, hoặc ghi chú thêm…", "Another answer, or a note…";
        ask_next: "Tiếp", "Next";
        ask_back: "Quay lại", "Back";
        ask_skip: "Bỏ qua", "Skip";
        ask_keys: "Phím 1–{n} để chọn, Enter để gửi", "Keys 1–{n} pick, Enter sends";
        ask_dismissed: "Đã bỏ qua, PUNI tự chọn", "Skipped: PUNI decides";
        ask_timeout: "Chưa có câu trả lời, PUNI tự chọn", "No answer: PUNI decides";
        ask_stopped: "Chưa trả lời", "Not answered";
        plan_ready: "Kế hoạch đã sẵn sàng", "The plan is ready";
        plan_ready_sub: "Chưa có gì bị thay đổi. Đọc kế hoạch ở trên rồi quyết định.", "Nothing has been changed yet. Read the plan above, then decide.";
        plan_remarks: "Muốn đổi gì trong kế hoạch?", "What should be different?";
        plan_start: "Bắt đầu làm", "Start";
        plan_start_asking: "Bắt đầu, hỏi trước mỗi thay đổi", "Start, ask before each change";
        plan_change: "Sửa kế hoạch", "Change the plan";
        plan_waiting: "Chờ bạn quyết định", "Waiting for you";
        plan_started: "Đã bắt đầu", "Started";
        plan_changing: "Đang sửa lại", "Being changed";
        plan_open_file: "Mở file kế hoạch", "Open the plan file";
        needs_you: "Đang chờ bạn", "Waiting for you";
        notify_question: "PUNI hỏi: {x}", "PUNI asks: {x}";
        notify_approval: "Cần bạn cho phép: {x}", "Needs your permission: {x}";
        notify_plan: "Kế hoạch đã sẵn sàng: {x}", "The plan is ready: {x}";
        coding_hooks: "Hooks: {pre} trước tool, {post} sau tool, {stop} khi xong lượt. Sửa trong config.json → tools.coding.hooks (không đọc từ repo).", "Hooks: {pre} before tools, {post} after tools, {stop} at turn end. Edit them in config.json → tools.coding.hooks (never read from a repository).";
        coding_todo: "Danh sách việc (todo_write) hiện phía trên ô soạn tin", "Task list (todo_write) shown above the composer";
        coding_git: "Tool git chỉ đọc (status, diff, log, blame…)", "Read-only git tool (status, diff, log, blame …)";
        coding_cli_tool: "Cho phép giao việc cho CLI lập trình đã cài (tool coding_agent)", "Let the agent hand tasks to installed coding CLIs (coding_agent tool)";
        coding_cli_timeout: "Thời gian tối đa mỗi việc (phút)", "Time limit per task (minutes)";
        coding_clis: "CLI lập trình", "Coding CLIs";
        coding_clis_help: "Mỗi CLI dùng đăng nhập riêng của nó (gói Claude, gói ChatGPT, tài khoản Google…) qua chính ứng dụng của hãng; PUNI không sao chép token của chúng.", "Each CLI uses its own sign-in (a Claude or ChatGPT plan, a Google account …) through the vendor's own app; PUNI does not copy their tokens.";
        coding_checking: "Đang kiểm tra…", "Checking …";
        coding_signed_in: "Đã đăng nhập", "Signed in";
        coding_not_signed_in: "Chưa đăng nhập", "Not signed in";
        coding_installed: "Đã cài", "Installed";
        coding_not_installed: "Chưa cài", "Not installed";
        coding_sign_in: "Đăng nhập", "Sign in";
        coding_sign_in_again: "Đăng nhập lại", "Sign in again";
        coding_install: "Cài đặt", "Install";
        coding_website: "Trang chủ", "Website";
        coding_refresh: "Kiểm tra lại", "Refresh";
        coding_terminal_opened: "Đã mở một cửa sổ dòng lệnh. Làm theo hướng dẫn trong đó rồi bấm Kiểm tra lại.", "A terminal window opened. Follow it, then press Refresh.";
        coding_import: "Nhập hội thoại từ CLI khác", "Import conversations from other CLIs";
        coding_import_help: "Tiếp tục ở PUNI một hội thoại của Claude Code, Codex, MiniMax, Aizen, pi, Qoder, OpenCode… Nó được chép thành một chat mới; nhập lại hay mở chat ấy thì nó được đồng bộ với bản gốc.", "Continue a conversation of Claude Code, Codex, MiniMax, Aizen, pi, Qoder, OpenCode… in PUNI. It is copied into a new chat; importing it again or opening that chat syncs it with the original.";
        coding_import_btn: "Nhập", "Import";
        coding_import_none: "Không tìm thấy hội thoại nào của các CLI lập trình trên máy này", "No conversations of coding CLIs were found on this computer";
        coding_import_none_in: "Không có hội thoại nào của {source} để nhập", "No {source} conversations to import";
        coding_imported: "Đã nhập thành chat mới: {title}", "Imported as a new chat: {title}";
        coding_import_all: "Tất cả", "All";
        coding_import_loading: "Đang đọc các hội thoại…", "Reading the conversations…";
        coding_sync_btn: "Đồng bộ", "Sync";
        coding_synced: "Đã đồng bộ {title}: thêm {n} tin nhắn", "Synced {title}: {n} new messages";
        coding_up_to_date: "{title} đã khớp với bản gốc", "{title} is up to date with the original";
        coding_imported_mark: "đã nhập", "imported";
        coding_sync_auto: "Tự đồng bộ {source}", "Keep {source} in sync";
        coding_sync_auto_help: "Mỗi phút: hội thoại mới của {source} (từ một tuần trước) thành chat, chat đã nhập nhận thêm những gì vừa nói bên đó.", "Every minute: new {source} conversations (from a week back) become chats, and imported chats get what was just said there.";
        coding_turns: "{n} lượt", "{n} turns";
        pairing_request: "{channel} · {sender} muốn nhắn với punibot. Duyệt mã này nếu đó là bạn hoặc người bạn tin. Người đó cũng sẽ hỏi được PUNI về các chat khác của bạn.", "{channel} · {sender} wants to message punibot. Approve this code if it is you or someone you trust. They will also be able to ask PUNI about your other chats.";
        later: "Để sau", "Later";
        turn_done: "Đã trả lời xong.", "Reply finished.";
        context_view: "Xem context", "Context";
        config_warnings: "Một số giá trị trong config.json không đọc được nên đang dùng mặc định: {x}. Bản gốc được giữ ở config.broken-*.json.", "Some values in config.json could not be read and use defaults: {x}. The original is kept as config.broken-*.json.";
        import_nanobot: "Nhập cấu hình từ nanobot", "Import settings from nanobot";
        import_none: "Không thấy {path}.", "{path} not found.";
        import_models: "Nhà cung cấp, model và preset", "Providers, model and presets";
        import_tools: "Cài đặt công cụ (khoá tìm kiếm web, quy tắc lệnh shell, tạo ảnh…)", "Tool settings (web search keys, shell rules, image generation…)";
        import_workspace: "Dùng chung thư mục workspace của nanobot (bộ nhớ, skill, lịch)", "Share nanobot's workspace folder (memory, skills, schedules)";
        import_help: "Giá trị từ nanobot sẽ ghi đè giá trị cùng tên; config hiện tại được sao lưu trước. Lịch sử chat của nanobot không được nhập.", "Values from nanobot replace the same settings here; the current config is backed up first. nanobot's chat history is not imported.";
        import_run: "Nhập", "Import";
        import_done: "Đã nhập. Bản sao config cũ: {path}", "Imported. Previous config saved as {path}";
        import_no_address: "Còn thiếu địa chỉ: {names}. nanobot gửi key của chúng tới OpenAI, PUNI thì không gửi đi đâu khi chưa có địa chỉ. Nếu key là của OpenAI, nhập https://api.openai.com/v1 trong Cài đặt → Nhà cung cấp.", "No address yet: {names}. nanobot sends their key to OpenAI; PUNI sends it nowhere without an address. If the key comes from OpenAI, enter https://api.openai.com/v1 in Settings → Providers.";
        background: "Ảnh nền", "Background";
        choose_image: "Chọn ảnh…", "Choose image…";
        background_opacity: "Độ rõ của ảnh nền", "Background visibility";
        turn_stopped: "Đã dừng.", "Stopped.";
        voice_input: "Nói để nhập (giọng nói thành chữ)", "Dictate (speech to text)";
        voice_stop: "Dừng và chuyển thành chữ", "Stop and transcribe";
        transcribing: "Đang chuyển giọng nói thành chữ…", "Transcribing…";
        voice_talk: "Nói chuyện với PUNI: nói xong là tự gửi", "Talk to PUNI: sent when you stop talking";
        voice_send_now: "Gửi ngay", "Send now";
        voice_nothing_heard: "Không nghe được gì, thử nói lại nhé.", "Nothing was heard, try again.";
        voice_unsent: "Phần đã nghe được nằm trong ô nhập, chưa gửi.", "What was understood is in the message box, not sent.";
        stop_speaking: "Dừng đọc", "Stop reading aloud";
        read_aloud: "Đọc to", "Read aloud";
        file_play: "Nghe", "Play";
        file_stop: "Dừng", "Stop";
        file_show: "Mở thư mục chứa tệp", "Show in folder";
        file_gone: "(tệp không còn)", "(the file is gone)";
        file_on: "Trên máy {x}:", "On {x}:";
        voice_conv_end: "Mình nghỉ nhé, cần thì gọi mình!", "I'll rest now, call me when you need me!";
        voice_in_conversation: "Đang nói chuyện: cứ nói, PUNI tự nghe và trả lời (bấm để kết thúc)", "Talking: just speak, PUNI listens and answers (click to end)";
        voice_conversation: "Nói chuyện liên tục: PUNI trả lời xong thì tự nghe tiếp, im lặng 10 giây thì nghỉ", "Keep talking: after each answer PUNI listens again, and rests after 10 seconds of silence";
        voice_sessions_help: "Mỗi tài khoản ElevenLabs là một phiên. Nhiều phiên thì đọc song song nhanh hơn (mỗi phiên free 2 yêu cầu cùng lúc với v3/v4, 4 với Flash/Turbo) và khi một phiên hết ký tự thì phiên khác đọc thay. Gói free chỉ dùng phi thương mại.", "Each ElevenLabs account is a session. With several, chunks are synthesized at once (a free account allows 2 requests at a time with v3/v4, 4 with Flash/Turbo) and when one runs out of characters another takes over. Free plans are for non-commercial use.";
        voice_add_session: "Thêm phiên từ eleven_tts.py…", "Add a session from eleven_tts.py…";
        voice_session_spent: "hết ký tự đến {when}", "out of characters until {when}";
        voice_session_expired: "đăng nhập hết hạn: nhập lại", "sign-in expired: import again";
        voice_session_ok: "đang dùng", "in use";
        voice_remove: "Xoá", "Remove";
        voice_parallel: "Đọc song song tối đa {n} đoạn cùng lúc.", "Up to {n} chunks are synthesized at once.";
        voice_tab: "Giọng nói", "Voice";
        settings_voice_sub: "Đọc câu trả lời bằng giọng ElevenLabs, nói chuyện với PUNI qua micro và cho linh vật lên tiếng.", "Read answers aloud with an ElevenLabs voice, talk to PUNI through the microphone, and let the mascot speak.";
        voice_account: "Tài khoản ElevenLabs", "ElevenLabs account";
        voice_account_help: "Phiên web: dùng tài khoản elevenlabs.io đã đăng nhập — lấy refresh token bằng F12 Console ngay bên dưới (không cần API key), tính vào hạn mức ký tự của tài khoản. Cũng có thể nhập từ eleven_tts.py nếu có. API key: lấy ở elevenlabs.io → Settings → API keys.", "Web session: use your signed-in elevenlabs.io account by pasting the refresh token from the F12 Console guide below (no API key needed; counted against the account's character quota). Importing from eleven_tts.py is also supported as an option. API key: from elevenlabs.io → Settings → API keys.";
        voice_auth_web: "Phiên web (eleven_tts.py)", "Web session (eleven_tts.py)";
        voice_auth_api: "API key", "API key";
        voice_import: "Nhập từ eleven_tts.py…", "Import from eleven_tts.py…";
        voice_imported: "Đã nhập phiên từ {source}.", "Imported the session from {source}.";
        voice_paste: "Hoặc dán refresh token", "Or paste a refresh token";
        voice_paste_save: "Lưu token", "Save token";
        voice_session: "Đã có phiên ({source})", "Session stored ({source})";
        voice_no_session: "Chưa có phiên: dán refresh token lấy từ trình duyệt (hướng dẫn F12 ngay bên dưới), hoặc nhập từ eleven_tts.py nếu có.", "No session yet: paste a refresh token from your browser (F12 guide below), or optionally import from eleven_tts.py.";
        voice_guide_title: "Cách lấy token trên trình duyệt (F12, không cần API key)", "How to get a token from your browser (F12, no API key)";
        voice_guide_steps: "1. Mở elevenlabs.io/app và đăng nhập tài khoản ElevenLabs.\n2. Bấm F12 → chọn tab Console (lần đầu trình duyệt có thể hỏi, gõ allow pasting rồi bấm Enter).\n3. Bấm \"Sao chép script\" bên dưới → dán vào Console → bấm Enter.\n4. Sao chép chuỗi token (bắt đầu bằng AMf-…) hiện ra, dán vào ô \"Dán refresh token\" ở trên rồi bấm Lưu token.\nMuốn thêm nhiều tài khoản: mở mỗi tài khoản ở một hồ sơ/cửa sổ ẩn danh riêng rồi lặp lại.", "1. Open elevenlabs.io/app and sign in to your ElevenLabs account.\n2. Press F12 → open the Console tab (if the browser blocks pasting, type allow pasting and press Enter).\n3. Click \"Copy script\" below → paste into Console → press Enter.\n4. Copy the token shown (starts with AMf-…), paste it into \"Or paste a refresh token\" above, and click Save token.\nMultiple accounts: sign in to each account in a separate browser profile/incognito window and repeat.";
        voice_copy_script: "Sao chép script", "Copy script";
        voice_script_copied: "Đã sao chép script! Mở elevenlabs.io → F12 → Console → dán và bấm Enter.", "Script copied! Open elevenlabs.io → F12 → Console → paste and press Enter.";
        voice_open_eleven: "Mở elevenlabs.io", "Open elevenlabs.io";
        voice_view_script: "Xem mã script", "View script";
        voice_sign_out: "Xoá phiên", "Remove session";
        voice_api_key: "API key", "API key";
        voice_voice: "Giọng đọc", "Voice";
        voice_voice_id: "Mã giọng", "Voice id";
        voice_load: "Tải danh sách giọng", "Load voices";
        voice_model: "Model", "Model";
        voice_default: "mặc định: {x}", "default: {x}";
        voice_stability: "Độ ổn định", "Stability";
        voice_similarity: "Độ giống giọng gốc", "Similarity";
        voice_volume: "Âm lượng", "Volume";
        voice_test: "Nghe thử", "Test the voice";
        voice_test_text: "Xin chào, mình là PUNI. Rất vui được nói chuyện với bạn!", "Hi, I'm PUNI. Nice to talk with you!";
        voice_usage: "Đã dùng {used} / {limit} ký tự tháng này ({tier}).", "Used {used} of {limit} characters this month ({tier}).";
        voice_check_usage: "Xem hạn mức", "Check the quota";
        voice_talking: "Nói chuyện", "Conversation";
        voice_enabled: "Bật giọng nói của PUNI", "PUNI's voice on";
        voice_speak: "Đọc câu trả lời", "Read answers aloud";
        voice_speak_voice: "Khi hỏi bằng micro", "When asked by voice";
        voice_speak_all: "Mọi câu trả lời", "Every answer";
        voice_speak_off: "Không đọc", "Never";
        voice_auto_send: "Nói xong là tự gửi (không cần bấm gửi)", "Send as soon as you finish talking";
        voice_auto_stop: "Tự dừng ghi âm khi bạn ngừng nói", "Stop recording when you pause";
        voice_mascot: "Linh vật nói câu thoại khi bạn tương tác (mỗi câu tạo một lần rồi lưu lại)", "The mascot says its lines aloud when you play with it (each line is made once, then kept)";
        voice_tags: "Cho phép thẻ cảm xúc như [laughs], [whispers] (model v3/v4)", "Allow voice tags such as [laughs], [whispers] (v3/v4 models)";
        voice_max_chars: "Đọc tối đa mỗi câu trả lời", "Read at most per answer";
        voice_chars: "ký tự", "characters";
        voice_stt: "Chuyển giọng nói thành chữ: {x}", "Speech to text: {x}";
        voice_stt_eleven: "ElevenLabs Scribe (cùng tài khoản)", "ElevenLabs Scribe (same account)";
        voice_stt_none: "chưa có: đăng nhập ElevenLabs ở trên, hoặc thêm khoá cho nhà cung cấp trong tools.transcription", "none yet: sign in to ElevenLabs above, or add a key for the provider in tools.transcription";
        voice_tip: "Gọi \"Hey PUNI\" hoặc bấm micro trong ô chat rồi cứ nói tự nhiên: bạn ngập ngừng giữa câu thì PUNI chờ nghe nốt, nói hết ý mới gửi và đọc câu trả lời. Muốn ngắt lời thì gọi \"Hey PUNI\" lần nữa hoặc bấm vào linh vật; nói \"thôi, cảm ơn\" để kết thúc.", "Say \"Hey PUNI\" or click the microphone in the chat box and talk naturally: when you hesitate in the middle of a sentence PUNI waits for the rest, and answers aloud once you are done. To interrupt, say \"Hey PUNI\" again or click the mascot; say \"that's all, thanks\" to end.";
        voice_quota: "ElevenLabs hết hạn mức tháng này nên mình chưa nghe hiểu được. Thêm tài khoản ở Cài đặt > Giọng nói nhé.", "ElevenLabs has no quota left this month, so I can't understand speech now. Add an account in Settings > Voice.";
        voice_intercepted: "Phần mềm diệt virus (như Kaspersky) đang chen vào kết nối tới ElevenLabs. Hãy loại PUNI.exe khỏi phần quét HTTPS của nó nhé.", "An antivirus (such as Kaspersky) gets in front of the connection to ElevenLabs. Please exclude PUNI.exe from its HTTPS scanning.";
        voice_mic_waits: "Micro chưa mở được. Nếu Kaspersky (hay phần mềm diệt virus khác) đang hỏi quyền micro cho PUNI, hãy chọn Cho phép (Allow) và tích ô ghi nhớ.", "The microphone does not open yet. If Kaspersky (or another antivirus) asks whether PUNI may use it, choose Allow and tick the box to remember.";
        voice_no_mic: "PUNI chưa dùng được micro. Có thể Kaspersky (hay phần mềm diệt virus khác) đang chặn: hãy cho phép PUNI.exe dùng micro trong đó. Nếu không, xem Cài đặt Windows > Quyền riêng tư > Micro.", "PUNI cannot use a microphone. Kaspersky (or another antivirus) may be blocking it: allow PUNI.exe to use the microphone there. If not, see Windows Settings > Privacy > Microphone.";
        voice_goodbye: "Vâng, cần gì cứ gọi \"Hey PUNI\" nhé!", "Okay! Just say \"Hey PUNI\" when you need me.";
        wake_title: "Gọi \"Hey PUNI\"", "Say \"Hey PUNI\"";
        wake_help: "PUNI luôn lắng nghe hai chữ này ngay trên máy bạn: không gửi gì lên mạng và không tốn hạn mức cho tới khi bạn gọi.", "PUNI listens for these two words on this PC: nothing is sent anywhere and no quota is used until you call.";
        wake_enabled: "Nghe gọi \"Hey PUNI\"", "Listen for \"Hey PUNI\"";
        wake_listening: "Đang nghe, nhưng chưa biết giọng bạn nên có thể bỏ sót. Hãy dạy giọng ở dưới, mất khoảng 10 giây.", "Listening, but it does not know your voice yet and may miss you. Teach it below, it takes about 10 seconds.";
        wake_knows_you: "Đang nghe và đã biết giọng bạn. Thử gọi \"Hey PUNI\" xem!", "Listening, and it knows your voice. Try saying \"Hey PUNI\"!";
        wake_starting: "Đang mở micro…", "Opening the microphone…";
        wake_no_recognizer: "Windows trên máy này chưa có bộ nhận giọng nói tiếng Anh. Thêm ở Cài đặt Windows > Thời gian & Ngôn ngữ > Giọng nói (English, United States).", "Windows has no English speech recognizer on this PC. Add it in Windows Settings > Time & Language > Speech (English, United States).";
        wake_no_transcription: "Cần đăng nhập ElevenLabs ở trên (hoặc khoá chuyển giọng nói thành chữ) để hiểu câu bạn nói sau khi gọi.", "Sign in to ElevenLabs above (or add a speech-to-text key) so what you say after the call is understood.";
        wake_sensitivity: "Độ nhạy", "Sensitivity";
        wake_strict: "Ít nhầm", "Strict";
        wake_normal: "Vừa", "Normal";
        wake_keen: "Nhạy", "Keen";
        wake_teach_help: "Dạy PUNI giọng của bạn: bấm nút rồi nói \"Hey PUNI\" 4 lần, mỗi lần cách nhau khoảng 2 giây, ngồi ở chỗ bạn hay ngồi. PUNI chỉ giữ đặc điểm âm thanh trên máy, không giữ bản ghi.", "Teach PUNI your voice: click, then say \"Hey PUNI\" 4 times with about 2 seconds between them, from where you usually sit. PUNI keeps how it sounds, on this PC, not the recording.";
        wake_teach: "Dạy giọng của tôi", "Teach it my voice";
        wake_teach_more: "Dạy thêm", "Teach it more";
        wake_say_it: "Nói \"Hey PUNI\" đi… ({n}/{all})", "Say \"Hey PUNI\"… ({n}/{all})";
        wake_understood: "Đã thuộc giọng bạn rồi. Gọi thử nhé!", "It knows your voice now. Give it a try!";
        wake_unclear: "Lần vừa rồi nghe không giống các lần trước. Nói lại \"Hey PUNI\" nhé.", "That did not sound like the others. Say \"Hey PUNI\" again.";
        wake_forget: "Quên giọng đã dạy", "Forget my voice";
        island_enable: "Dynamic Island trên đỉnh màn hình", "Dynamic Island at the top of the screen";
        island_nav: "Dynamic Island", "Dynamic Island";
        island_starting: "Đảo đang khởi động…", "The island is starting…";
        island_off: "Đảo đang tắt. Bật nó ở mục Chung để chỉnh cài đặt của đảo tại đây.", "The island is off. Turn it on under General to change its settings here.";
        island_help: "Đảo ở mép màn hình, chạy ngay trong PUNI: nhạc kèm lời, lịch, thời tiết, việc cần làm, hẹn giờ… và trang PUNI để hỏi AI ngay trên đảo. Khi PUNI đang làm việc, đảo hiện dòng trạng thái; câu trả lời hiện thành thông báo trên đảo. Agent có công cụ island để hẹn giờ, thêm việc và hiện thông báo. Cài đặt riêng của đảo nằm ở nhóm Dynamic Island bên trái trang này (bánh răng trên đảo cũng mở đến đây). Dựa trên xiaotang-daozai (MIT).", "The island at the edge of the screen, running inside PUNI: music with lyrics, calendar, weather, to-dos, timers… and a PUNI page to ask the AI right on the island. While PUNI works the island shows a status line; answers appear as island notices. The agent has an island tool for timers, to-dos and notices. The island's own settings are in the Dynamic Island group on the left of this page (the gear on the island opens them here too). Based on xiaotang-daozai (MIT).";
        notify_on_done: "Thông báo Windows khi PUNI trả lời xong hoặc cần bạn quyết định (lúc cửa sổ không ở trước)", "Windows notification when PUNI finishes or needs your decision (while the window is not in front)";
        show_diff: "Xem thay đổi", "Show changes";
        nav_automations: "Tự động hoá", "Automations";
        nav_crew: "PUNI Crew", "PUNI Crew";
        nav_skills: "Skill và ứng dụng", "Skills & apps";
        nav_usage: "Thống kê", "Usage";
        crew_dock: "PUNI Crew", "PUNI Crew";
        lang_template: "Tạo file mẫu…", "Make a template…";
        lang_template_help: "Ghi lang/template.json với mọi chuỗi tiếng Anh. Dịch rồi lưu thành lang/<mã>.json (ví dụ fr.json) để thêm ngôn ngữ.", "Writes lang/template.json with every string in English. Translate it and save it as lang/<code>.json (for example fr.json) to add a language.";
        hero_greeting: "PUNI có thể giúp gì cho bạn hôm nay?", "How can PUNI help you today?";
        hero_subtitle: "Trợ lý AI tốc độ cao trên máy tính với công cụ, kỹ năng, tự động hóa và bộ nhớ cục bộ.", "Fast, private desktop AI with tools, skills, automations and local memory.";
        prompt_1_label: "Tóm tắt thư mục", "Summarize a folder";
        prompt_1_text: "Kiểm tra thư mục làm việc và tóm tắt cấu trúc dự án cùng các tệp quan trọng.", "Inspect my workspace folder and summarize the project structure and key files.";
        prompt_2_label: "Viết script tự động", "Write a script";
        prompt_2_text: "Giúp tôi viết một script gọn gàng để tự động hóa công việc lặp lại.", "Help me write a clean, well-structured script to automate a repetitive task.";
        prompt_3_label: "Tìm kiếm thông tin", "Research the web";
        prompt_3_text: "Tìm kiếm thông tin mới nhất trên web và tóm tắt ngắn gọn kèm nguồn.", "Search the web for the latest information and give me a concise summary with sources.";
        prompt_4_label: "Lên lịch tự động", "Schedule a task";
        prompt_4_text: "Tạo một tác vụ tự động chạy hằng ngày và gửi bản tóm tắt cho tôi.", "Create a scheduled automation task that runs daily and sends me a briefing.";
        copied: "Đã sao chép", "Copied";
        thinking_label: "Đang suy nghĩ", "Thinking";
        elapsed_s: "{s} giây", "{s}s";
        elapsed_m: "{m} phút {s} giây", "{m}m {s}s";
        jump_latest: "Xuống tin mới nhất", "Jump to latest";
        jump_new: "{n} mới", "{n} new";
        older_messages: "Xem phần cũ hơn", "Show older messages";
        thought: "Đã suy nghĩ", "Thought";
        thought_for: "Đã suy nghĩ {d}", "Thought for {d}";
        worked_for: "Đã làm {d}", "Worked for {d}";
        stopped_after: "Đã dừng sau {d}", "Stopped after {d}";
        unread_done: "Đã xong khi bạn không xem", "Finished while you were away";
        unread_failed: "Gặp lỗi khi bạn không xem", "Failed while you were away";
        shortcuts: "Phím tắt", "Keyboard shortcuts";
        queued_edit: "Lấy lại để sửa", "Take back to edit";
        queued_remove: "Không gửi nữa", "Don't send";
        key_search: "Tìm chat", "Search chats";
        key_next_chat: "Chat kế tiếp", "Next chat";
        key_prev_chat: "Chat trước", "Previous chat";
        key_sidebar: "Ẩn / hiện thanh bên", "Show or hide the sidebar";
        key_newline: "Xuống dòng", "New line";
        key_stop: "Dừng câu trả lời, hoặc thôi sửa tin cũ", "Stop the answer, or cancel an edit";
        key_last_message: "Lấy lại tin vừa gửi (ô nhập trống)", "Last message again (empty box)";
        chat_more: "Tùy chọn khác", "More actions";
        settings_channels_sub: "Trò chuyện với PUNI qua Telegram, Discord, Slack và các nền tảng khác.", "Talk to PUNI from Telegram, Discord, Slack and other platforms.";
        settings_mcp_sub: "Máy chủ MCP cho agent thêm công cụ, tài nguyên và prompt.", "MCP servers give the agent more tools, resources and prompts.";
        settings_plugins_sub: "Gói mở rộng gồm skill và máy chủ MCP trong workspace.", "Extension packs with skills and MCP servers in the workspace.";
        channels_options: "Tuỳ chọn chung", "Shared options";
        settings_general_sub: "Ngôn ngữ, giao diện, khởi động và tích hợp máy tính.", "Language, appearance, startup and desktop integration.";
        settings_models_sub: "Cấu hình mô hình mặc định, mức suy luận và preset nhanh.", "Configure default models, thinking effort and quick presets.";
        settings_providers_sub: "Kết nối nhà cung cấp, thêm model của họ và chỉnh từng model cho hợp.", "Connect providers, add their models and fit each one.";
        settings_api_sub: "Máy chủ tương thích OpenAI cục bộ và mã truy cập.", "Local OpenAI-compatible server and access token.";
        mascot: "Linh vật", "Mascot";
        mascot_show: "Bật linh vật PUNI", "Enable PUNI mascot";
        mascot_toggle_tip: "Bật / tắt linh vật (chuột phải để đổi Ngoài màn hình / Trong app)", "Toggle mascot on/off (right-click to switch Desktop Pet / In-app)";
        mascot_hide: "Ẩn linh vật", "Hide mascot";
        mascot_scale: "Kích thước linh vật", "Mascot size";
        mascot_outfit: "Đổi trang phục", "Change outfit";
        mascot_outfit_row: "Trang phục linh vật", "Mascot outfit";
        mascot_help: "Nhấp, xoa đầu, kéo thả hoặc chuột phải vào linh vật để tương tác và đổi động tác.", "Click, headpat, drag, or right-click the mascot to interact and trigger gestures.";
        mascot_reset_pos: "Về góc phải", "Return to corner";
        mascot_size_s: "Cỡ nhỏ", "Small size";
        mascot_size_m: "Cỡ vừa", "Medium size";
        mascot_size_l: "Cỡ lớn", "Large size";
        mascot_say_hello: "Xin chào! PUNI sẵn sàng giúp bạn rồi đây!", "Hi there! PUNI is ready to help!";
        mascot_say_pat: "Hehe, xoa đầu dễ chịu quá đi!", "Hehe, headpats feel so nice!";
        mascot_say_poke: "Ơ kìa! Cần mình giúp gì cứ nhắn nhé!", "Hey! Just ask if you need anything!";
        mascot_say_tail: "Á, đừng nghịch đuôi xù của mình chứ!", "Eep, watch the fluffy tails!";
        mascot_say_cheer: "Hoàn thành rồi! Giỏi quá đi!", "All done! Great job!";
        mascot_say_dance: "Cùng thư giãn một chút nào!", "Let's take a fun little dance break!";
        mascot_say_think: "Để mình suy nghĩ và xử lý giúp bạn...", "Let me think and work on that...";
        mascot_say_nap: "Mình chợp mắt một chút nhé...", "Taking a quick cozy nap...";
        mascot_say_error: "Ôi, có chút trục trặc rồi, thử lại nhé!", "Oops, hit a small snag — let's check it!";
        mascot_show_mesh: "Hiện lưới Live2D", "Show Live2D mesh";
        mascot_desktop_mode: "Cho linh vật ra ngoài màn hình (Desktop Pet)", "Float mascot outside window (Desktop Pet)";
        mascot_pop_out: "Cho ra ngoài màn hình", "Float on desktop";
        mascot_recall_app: "Gọi về trong ứng dụng", "Recall inside app";
        mascot_click_through: "Khóa xuyên chuột (giữ Ctrl để kéo)", "Click-through lock (hold Ctrl to interact)";
        mascot_reset_all: "Đặt lại vị trí & kích thước", "Reset position & size";
        mascot_pet_failed: "Linh vật không ra được màn hình nên đang ở trong ứng dụng.", "The mascot could not go onto the desktop, so she stays inside the app.";
        mascot_pet_err_gpu: "Không có card đồ hoạ DirectX 12 nào trên máy vẽ được linh vật ngoài màn hình.", "No DirectX 12 graphics card on this PC could draw the mascot on the desktop.";
        mascot_pet_err_dcomp: "Windows không tạo được lớp trong suốt (DirectComposition) để linh vật đứng trên màn hình.", "Windows could not make the transparent layer (DirectComposition) the mascot stands on.";
        mascot_pet_err_driver: "Trình điều khiển (driver) card đồ hoạ bị lỗi khi vẽ linh vật. Cập nhật driver card đồ hoạ có thể khắc phục.", "The graphics card's driver crashed while drawing the mascot. Updating the graphics driver may fix it.";
        mascot_pet_err_crash: "Linh vật ngoài màn hình bị dừng đột ngột nhiều lần liên tiếp.", "The desktop mascot stopped unexpectedly several times in a row.";
        mascot_pet_err_spawn: "Không mở được tiến trình linh vật (phần mềm diệt virus có thể đã chặn).", "The mascot's process could not be started (an antivirus may have blocked it).";
        mascot_pet_err_start: "Không khởi động được phần đồ hoạ của linh vật ngoài màn hình.", "The graphics for the desktop mascot could not be started.";
        mascot_pet_retry: "Thử lại", "Try again";
        mascot_pet_open_log: "Mở nhật ký", "Open log";
        mascot_pet_detail: "Chi tiết kỹ thuật", "Technical details";
        mascot_pet_notify_title: "Linh vật ở lại trong ứng dụng", "The mascot stays inside the app";
        mascot_pet_notify_hint: "Xem lý do và thử lại trong Cài đặt → Chung.", "See why and try again in Settings → General.";
        mascot_size_xl: "Cỡ rất lớn", "XL size";
        mascot_size_2xl: "Cỡ siêu lớn", "2XL size";
        mascot_say_love: "Cảm ơn bạn nhiều nha! Mình vui lắm luôn!", "Thank you so much! That makes me really happy!";
        mascot_say_curious: "Ồ, câu hỏi thú vị đấy! Để mình xem kỹ nhé...", "Ooh, interesting question! Let me look closely...";
        mascot_say_sorry: "Đừng lo nhé, mình sẽ cùng bạn kiểm tra lại từng bước!", "Don't worry, let's check it together step by step!";
        mascot_say_coding: "Đang bắt tay vào xử lý code đây!", "Getting right into the code!";
        mascot_say_excited: "Quá đỉnh luôn! Xong đẹp rồi nhé!", "Awesome! Turned out super cleanly!";
        mascot_say_goodnight: "Chúc bạn nghỉ ngơi thật ngon nhé!", "Have a wonderfully restful night!";
    }
}

/// Every string table, for the pack template. New tables are added here.
pub fn all_tables() -> Vec<(&'static str, &'static [(&'static str, &'static str)])> {
    vec![
        (Tr::PREFIX, Tr::KEYS),
        (crate::usage_page::UsageTr::PREFIX, crate::usage_page::UsageTr::KEYS),
        (crate::context_view::ContextTr::PREFIX, crate::context_view::ContextTr::KEYS),
        (crate::automations_page::AutoTr::PREFIX, crate::automations_page::AutoTr::KEYS),
        (crate::skills_page::SkillsTr::PREFIX, crate::skills_page::SkillsTr::KEYS),
        (crate::steps::StepsTr::PREFIX, crate::steps::StepsTr::KEYS),
        (crate::rules_page::RulesTr::PREFIX, crate::rules_page::RulesTr::KEYS),
        (crate::remote_page::RemoteTr::PREFIX, crate::remote_page::RemoteTr::KEYS),
        (crate::crew_page::CrewTr::PREFIX, crate::crew_page::CrewTr::KEYS),
        (crate::settings::SettingsTr::PREFIX, crate::settings::SettingsTr::KEYS),
    ]
}

pub fn tr(lang: &Lang) -> &'static Tr {
    Tr::get(lang)
}

/// Write `<data>/lang/template.json` with every key of `tables` in English.
pub fn write_template(tables: &[(&str, &[(&str, &str)])]) -> std::io::Result<std::path::PathBuf> {
    let mut strings = serde_json::Map::new();
    for (prefix, keys) in tables {
        for (k, en) in *keys {
            let full = if prefix.is_empty() { k.to_string() } else { format!("{prefix}.{k}") };
            strings.insert(full, serde_json::Value::String(en.to_string()));
        }
    }
    let doc = serde_json::json!({ "name": "My language", "base": "en", "strings": strings });
    std::fs::create_dir_all(lang_dir())?;
    let path = lang_dir().join("template.json");
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap_or_default())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_language_pack_overrides_and_falls_back() {
        // (In the data folder all these tests share: another one would move theirs.)
        std::fs::create_dir_all(lang_dir()).unwrap();
        std::fs::write(lang_dir().join("fr.json"), r#"{"name": "Français", "base": "en", "strings": {"new_chat": "Nouveau chat"}}"#).unwrap();
        let t = tr(&Lang::Custom("fr".into()));
        assert_eq!(t.new_chat, "Nouveau chat");
        assert_eq!(t.settings, EN_SETTINGS);
        assert_eq!(custom_languages(), vec![("fr".to_string(), "Français".to_string())]);
        let path = write_template(&all_tables()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(v["strings"]["new_chat"], "New chat");
        assert_eq!(serde_json::to_string(&Lang::Custom("fr".into())).unwrap(), "\"fr\"");
        assert_eq!(serde_json::from_str::<Lang>("\"en\"").unwrap(), Lang::En);
        // What knows two languages only takes the one the pack is based on.
        std::fs::write(lang_dir().join("nam.json"), r#"{"name": "Giọng Nam", "base": "vi", "strings": {}}"#).unwrap();
        let base = |code: &str| Lang::from(code.to_string()).base();
        assert_eq!([base("vi"), base("en"), base("fr"), base("nam"), base("no-such-pack")], ["vi", "en", "en", "vi", "en"]);
        let _ = std::fs::remove_dir_all(lang_dir());
    }

    const EN_SETTINGS: &str = Tr::EN.settings;
}
