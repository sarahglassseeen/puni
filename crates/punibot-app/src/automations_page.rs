//! The Automations page (main area, opened from the sidebar): scheduled jobs
//! (list or month calendar), local triggers and the heartbeat. New jobs come
//! from a form or from a description the model turns into a draft.

#[path = "automations_calendar.rs"]
mod automations_calendar;
#[path = "automations_form.rs"]
mod automations_form;

use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextFormat};
use punibot_core::automation::{self, LocalTrigger};
use punibot_core::config::{save_config, Config};
use punibot_core::cron_jobs::{self, CronJobItem, CronScheduleSpec, JobDraft};
use punibot_core::runtime::Runtime;
use punibot_core::sessions::{self, SessionSummary};
use punibot_core::state::AppState;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Lang;
use crate::platform;
use crate::style::{self, Palette};
use automations_calendar::Calendar;
use automations_form::{fmt_local, schedule_words, when_words, JobForm};

crate::tr_table! {
    pub struct AutoTr ("automations") {
        title: "Tự động hoá", "Automations";
        subtitle: "Tác vụ chạy theo lịch, trigger cục bộ và heartbeat.", "Scheduled tasks, local triggers and the heartbeat.";
        view_list: "Danh sách", "List";
        view_calendar: "Lịch", "Calendar";
        new_task: "Tác vụ mới", "New task";
        describe_hint: "Mô tả tác vụ, ví dụ: các ngày trong tuần lúc 8:30 nhắc tôi kiểm tra email", "Describe a task, e.g. every weekday at 8:30 remind me to check email";
        draft: "Soạn bằng AI", "Draft with AI";
        drafting: "Đang soạn bản nháp…", "Drafting…";
        draft_failed: "Không soạn được: {e}", "Could not draft: {e}";
        draft_review: "Bản nháp từ mô tả của bạn. Kiểm tra lại rồi bấm Tạo; chưa có gì được lưu.", "Drafted from your description. Check it, then press Create; nothing is saved yet.";
        tasks: "Tác vụ theo lịch", "Scheduled tasks";
        no_tasks: "Chưa có tác vụ nào. Mô tả một tác vụ ở trên hoặc bấm Tác vụ mới.", "No tasks yet. Describe one above or press New task.";
        no_match: "Không có tác vụ nào khớp bộ lọc.", "No task matches this filter.";
        filter_all: "Tất cả", "All";
        filter_active: "Đang bật", "Active";
        filter_paused: "Tạm dừng", "Paused";
        filter_failed: "Cần xem lại", "Needs attention";
        status_running: "Đang chạy", "Running";
        status_paused: "Tạm dừng", "Paused";
        status_failed: "Lỗi", "Failed";
        status_ok: "Thành công", "Completed";
        status_never: "Chưa chạy", "Not run yet";
        status_queued: "Đã chuyển vào lượt đang chạy", "Handed to the running turn";
        status_cancelled: "Đã huỷ", "Cancelled";
        status_interrupted: "Bị gián đoạn", "Interrupted";
        status_quiet: "Không có gì mới", "Nothing new";
        status_missed: "Bỏ lỡ, PUNI không mở lúc đó", "Missed, PUNI was not on";
        status_retry: "Lỗi, thử lại {t} (lần {n})", "Failed, trying again {t} (try {n})";
        paused_failed: "Tạm dừng vì lỗi {n} lần liên tiếp", "Paused after {n} failed runs in a row";
        check: "Kiểm tra trước", "Check first";
        check_change: "chỉ chạy khi kết quả thay đổi", "goes on only when its output changes";
        next_run: "Lần tới", "Next";
        last_run: "Lần trước", "Last run";
        no_next: "không có", "none";
        chat: "Chat", "Chat";
        own_chat: "Chat riêng của tác vụ", "Its own chat";
        one_shot: "chạy một lần rồi xoá", "runs once, then removed";
        run_now: "Chạy ngay", "Run now";
        pause: "Tạm dừng", "Pause";
        resume: "Tiếp tục", "Resume";
        edit: "Sửa", "Edit";
        delete: "Xoá", "Delete";
        open_chat: "Mở chat", "Open chat";
        history: "Các lần chạy gần đây ({n})", "Recent runs ({n})";
        no_history: "Chưa chạy lần nào.", "Has not run yet.";
        delete_task_confirm: "Xoá tác vụ “{name}”? Tin nhắn trong chat vẫn được giữ.", "Delete the task “{name}”? Chat messages are kept.";
        delete_trigger_confirm: "Xoá trigger “{name}”? Lệnh gọi nó sẽ không còn tác dụng.", "Delete the trigger “{name}”? Commands that fire it will stop working.";
        cancel: "Huỷ", "Cancel";
        saved: "Đã lưu", "Saved";
        created: "Đã tạo tác vụ “{name}”", "Created the task “{name}”";
        started: "Đã bắt đầu chạy “{name}”", "Started “{name}”";
        form_new: "Tác vụ mới", "New task";
        form_edit: "Sửa tác vụ", "Edit task";
        name: "Tên", "Name";
        message: "Nội dung", "Message";
        message_hint: "Điều PUNI sẽ làm mỗi lần chạy", "What PUNI does at each run";
        schedule: "Lịch", "Schedule";
        kind_once: "Một lần", "Once";
        kind_every: "Lặp lại", "Interval";
        kind_daily: "Hằng ngày", "Daily";
        kind_weekly: "Hằng tuần", "Weekly";
        kind_monthly: "Hằng tháng", "Monthly";
        kind_cron: "Cron", "Cron";
        date: "Ngày", "Date";
        time: "Giờ", "Time";
        every: "Mỗi", "Every";
        unit_sec: "giây", "seconds";
        unit_min: "phút", "minutes";
        unit_hour: "giờ", "hours";
        unit_day: "ngày", "days";
        days: "Các ngày", "Days";
        day_of_month: "Ngày trong tháng", "Day of month";
        cron_expr: "Biểu thức cron", "Cron expression";
        cron_help: "5 trường: phút giờ ngày tháng thứ (0 hoặc 7 = Chủ nhật), ví dụ 30 8 * * 1-5. Ghi cả ngày trong tháng và thứ thì đúng một trong hai là chạy; muốn đúng cả hai mới chạy thì bật công tắc hiện ra bên dưới.", "5 fields: minute hour day month weekday (0 or 7 = Sunday), e.g. 30 8 * * 1-5. With both a day of the month and a weekday it runs on every day that fits either; to run only on days that fit both, turn on the switch that then shows below.";
        both_days: "Chỉ chạy khi đúng cả ngày trong tháng lẫn thứ", "Only on days that fit both the date and the weekday";
        timezone: "Múi giờ", "Time zone";
        tz_hint: "trống = giờ máy ({tz}); UTC; +07:00", "empty = this computer ({tz}); UTC; +07:00";
        target: "Báo vào chat", "Report to chat";
        preview_next: "chạy lần tới {t}", "next run {t}";
        never_runs: "Lịch này không bao giờ chạy.", "This schedule never runs.";
        create: "Tạo", "Create";
        save: "Lưu", "Save";
        err_name: "Nhập tên tác vụ.", "Enter a task name.";
        err_message: "Nhập nội dung cần làm.", "Enter what the task should do.";
        err_time: "Giờ phải có dạng HH:MM.", "Time must look like HH:MM.";
        err_date: "Ngày phải có dạng YYYY-MM-DD.", "Date must look like YYYY-MM-DD.";
        err_future: "Chọn thời điểm trong tương lai.", "Choose a time in the future.";
        err_days: "Chọn ít nhất một ngày.", "Pick at least one day.";
        err_interval: "Khoảng lặp phải là số dương.", "The interval must be a positive number.";
        w_once: "Một lần lúc {t}", "Once at {t}";
        w_every: "Mỗi {n} {unit}", "Every {n} {unit}";
        w_daily: "Hằng ngày lúc {t}", "Daily at {t}";
        w_weekdays: "Thứ 2 – thứ 6 lúc {t}", "Weekdays at {t}";
        w_weekly: "Mỗi {days} lúc {t}", "Every {days} at {t}";
        w_monthly: "Ngày {d} hằng tháng lúc {t}", "Monthly on day {d} at {t}";
        w_hourly: "Mỗi giờ vào phút {m}", "Hourly at :{m}";
        w_cron: "Cron {expr}", "Cron {expr}";
        w_either_day: "chạy khi đúng ngày trong tháng hoặc đúng thứ", "on every day that fits the day of the month or the weekday";
        w_both_days: "chỉ chạy khi đúng cả ngày trong tháng lẫn thứ", "only on days that fit both the day of the month and the weekday";
        weekdays_short: "T2,T3,T4,T5,T6,T7,CN", "Mon,Tue,Wed,Thu,Fri,Sat,Sun";
        month_names: "Tháng 1,Tháng 2,Tháng 3,Tháng 4,Tháng 5,Tháng 6,Tháng 7,Tháng 8,Tháng 9,Tháng 10,Tháng 11,Tháng 12", "January,February,March,April,May,June,July,August,September,October,November,December";
        month_title: "{month} năm {year}", "{month} {year}";
        today: "Hôm nay", "Today";
        tomorrow: "Ngày mai", "Tomorrow";
        short_date: "{d}/{m}", "{mon} {d}";
        prev_month: "Tháng trước", "Previous month";
        next_month: "Tháng sau", "Next month";
        legend_planned: "Dự kiến", "Planned";
        legend_done: "Đã chạy", "Done";
        legend_failed: "Lỗi", "Failed";
        more: "+{n} nữa", "+{n} more";
        more_runs: "Còn nhiều lần chạy khác trong ngày.", "More runs on this day.";
        pick_day: "Bấm vào một ngày để xem các lần chạy.", "Click a day to see its runs.";
        no_runs_day: "Không có lần chạy nào trong ngày này.", "No runs on this day.";
        cal_note: "Tác vụ đang tạm dừng không có lần chạy dự kiến.", "Paused tasks have no planned runs.";
        triggers: "Trigger cục bộ", "Local triggers";
        triggers_help: "Script hoặc chương trình trên máy này gửi tin vào một chat bằng lệnh của trigger.", "Scripts or programs on this computer send a message into a chat with the trigger's command.";
        no_triggers: "Chưa có trigger nào.", "No triggers yet.";
        copy: "Sao chép", "Copy";
        copied: "Đã sao chép", "Copied";
        enable: "Bật", "Enable";
        disable: "Tắt", "Disable";
        disabled: "Đã tắt", "Disabled";
        enabled: "Đang bật", "Enabled";
        new_trigger: "Trigger mới:", "New trigger:";
        trigger_name_hint: "Tên, ví dụ: build xong", "Name, e.g. build finished";
        pick_chat: "Chọn chat…", "Choose a chat…";
        no_chats: "Chưa có chat nào. Hãy chat với PUNI trước.", "No chats yet. Chat with PUNI first.";
        add: "Thêm", "Add";
        heartbeat: "Heartbeat", "Heartbeat";
        heartbeat_help: "Định kỳ đọc HEARTBEAT.md, làm các việc trong mục “## Active Tasks” và chỉ báo khi có điều đáng nói, vào chat gần nhất của riêng bạn: chat trong app, hoặc chat riêng ở một kênh khi kênh đó chỉ cho phép mình bạn. Không bao giờ báo vào nhóm hay chat của người khác.", "Periodically reads HEARTBEAT.md, does the tasks under “## Active Tasks” and reports only when something is worth telling, to the latest chat of your own: one in the app, or the private one of a channel that lets in nobody but you. Never to a group or somebody else's chat.";
        hb_enabled: "Bật heartbeat", "Heartbeat on";
        hb_interval: "Mỗi (phút)", "Every (minutes)";
        hb_active: "HEARTBEAT.md có việc cần làm.", "HEARTBEAT.md has active tasks.";
        hb_idle: "HEARTBEAT.md chưa có việc nào trong “## Active Tasks”: heartbeat không làm gì.", "HEARTBEAT.md has no tasks under “## Active Tasks”: the heartbeat does nothing.";
        hb_state_active: "Có việc", "Has tasks";
        hb_state_idle: "Chưa có việc", "No tasks";
        hb_open: "Mở HEARTBEAT.md", "Open HEARTBEAT.md";
        hb_running: "Đang chạy heartbeat…", "Running the heartbeat…";
        hb_result: "Heartbeat: {r}", "Heartbeat: {r}";
        error: "Lỗi", "Error";
    }
}

/// Word for a recorded run status.
pub(crate) fn status_word(t: &AutoTr, status: &str) -> &'static str {
    match status {
        "ok" => t.status_ok,
        "error" => t.status_failed,
        "queued" => t.status_queued,
        "cancelled" => t.status_cancelled,
        "interrupted" => t.status_interrupted,
        "quiet" | "nothing" => t.status_quiet,
        "missed" => t.status_missed,
        _ => t.status_never,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Calendar,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Active,
    Paused,
    Failed,
}

impl Filter {
    fn keeps(self, j: &CronJobItem) -> bool {
        match self {
            Filter::All => true,
            Filter::Active => j.enabled,
            Filter::Paused => !j.enabled,
            Filter::Failed => j.paused_by_failure || matches!(j.last_status.as_deref(), Some("error" | "interrupted" | "missed")),
        }
    }
}

/// What the page shows, reloaded every few seconds.
#[derive(Default)]
struct Data {
    cfg: Config,
    workspace: PathBuf,
    jobs: Vec<CronJobItem>,
    triggers: Vec<LocalTrigger>,
    /// Chats that can receive reports: (session key, label).
    chats: Vec<(String, String)>,
    /// Every known session (also archived ones), for names.
    all_sessions: Vec<SessionSummary>,
    hb_active: bool,
    /// What is wrong with the job list itself.
    trouble: Option<String>,
}

impl Data {
    fn chat_label(&self, key: &str) -> String {
        match self.all_sessions.iter().find(|s| s.key == key) {
            Some(s) => session_label(s),
            None => key.to_string(),
        }
    }
}

fn session_label(s: &SessionSummary) -> String {
    let title = s.display_title();
    match s.key.split_once(':') {
        Some((ch, _)) if !s.key.starts_with(punibot_core::events::LOCAL_SESSION_PREFIX) => format!("{ch} · {title}"),
        _ => title,
    }
}

/// Something the user clicked, applied after drawing.
enum Action {
    RunNow(CronJobItem),
    SetEnabled(String, bool),
    Edit(CronJobItem),
    AskDelete(Pending),
    OpenChat(String),
    TriggerEnabled(String, bool),
    CreateTrigger,
    HbEnabled(bool),
    HbInterval(u32),
    HbOpen,
    HbRun,
}

#[derive(Clone)]
enum Pending {
    Job { id: String, name: String },
    Trigger { id: String, name: String },
}

pub struct AutomationsPage {
    view: View,
    filter: Filter,
    data: Data,
    loaded_at: Option<Instant>,
    /// Bumped when the job list changes (the calendar caches per generation).
    generation: u64,
    jobs_fingerprint: String,
    describe: String,
    drafting: bool,
    draft_result: Arc<Mutex<Option<Result<JobDraft, String>>>>,
    form: Option<JobForm>,
    confirm: Option<Pending>,
    trigger_name: String,
    trigger_chat: Option<String>,
    copied: Option<(String, Instant)>,
    /// The minutes of the heartbeat while they are dragged.
    hb_dragged: Option<u32>,
    hb_running: bool,
    hb_result: Arc<Mutex<Option<String>>>,
    hb_last: Option<String>,
    msg: Option<(String, bool)>,
    calendar: Calendar,
    open_chat: Option<String>,
}

impl Default for AutomationsPage {
    fn default() -> Self {
        Self {
            view: View::List,
            filter: Filter::All,
            data: Data::default(),
            loaded_at: None,
            generation: 0,
            jobs_fingerprint: String::new(),
            describe: String::new(),
            drafting: false,
            draft_result: Arc::new(Mutex::new(None)),
            form: None,
            confirm: None,
            trigger_name: String::new(),
            trigger_chat: None,
            copied: None,
            hb_dragged: None,
            hb_running: false,
            hb_result: Arc::new(Mutex::new(None)),
            hb_last: None,
            msg: None,
            calendar: Calendar::default(),
            open_chat: None,
        }
    }
}

impl AutomationsPage {
    /// A chat the user asked to open (session key); the app switches to it.
    #[allow(dead_code)]
    pub fn take_open_chat(&mut self) -> Option<String> {
        self.open_chat.take()
    }

    fn refresh(&mut self, rt: &Runtime, state: &Arc<AppState>, force: bool) {
        if !force && self.loaded_at.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        self.loaded_at = Some(Instant::now());
        let cfg = rt.block_on(async { state.config.read().await.clone() });
        let ws = PathBuf::from(&cfg.agents.defaults.workspace);
        let jobs = cron_jobs::load_jobs(&cfg);
        let fingerprint = serde_json::to_string(&jobs).unwrap_or_default();
        if fingerprint != self.jobs_fingerprint {
            self.jobs_fingerprint = fingerprint;
            self.generation += 1;
        }
        let mut all = rt.block_on(sessions::list(state, false));
        let chats = all.iter().filter(|s| !s.key.contains(":cron-")).map(|s| (s.key.clone(), session_label(s))).collect();
        all.extend(rt.block_on(sessions::list(state, true)));
        let hb_active = std::fs::read_to_string(ws.join("HEARTBEAT.md")).map(|s| automation::heartbeat_has_active_tasks(&s)).unwrap_or(false);
        let trouble = cron_jobs::store_trouble(&cfg);
        self.data = Data { triggers: automation::list_triggers(&ws), workspace: ws, cfg, jobs, chats, all_sessions: all, hb_active, trouble };
    }

    fn info(&mut self, text: impl Into<String>) {
        self.msg = Some((text.into(), false));
    }

    fn error(&mut self, text: impl Into<String>) {
        self.msg = Some((text.into(), true));
    }

    pub fn show(&mut self, ui: &mut egui::Ui, lang: &Lang, rt: &Runtime, state: &Arc<AppState>) {
        let t = AutoTr::get(lang);
        self.refresh(rt, state, false);
        self.poll_background(t);
        if self.drafting || self.hb_running {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else {
            ui.ctx().request_repaint_after(Duration::from_secs(5));
        }
        let p = *style::palette(ui);

        let mut actions = Vec::new();
        egui::ScrollArea::vertical().id_salt("auto-scroll").auto_shrink([false, false]).show(ui, |ui| {
            // One centred column, like the old WebUI's pages.
            // Leave room for the scroll bar on the right.
            let width = (ui.available_width() - 16.0).min(880.0);
            let pad = ((ui.available_width() - width) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(pad);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.add_space(6.0);
                    self.header(ui, t);
                    self.describe_row(ui, t, rt, state);
                    if let Some(trouble) = &self.data.trouble {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            crate::icons::show(ui, crate::icons::Icon::ALERT, 16.0, p.danger);
                            ui.add(egui::Label::new(RichText::new(trouble).size(12.5).color(p.danger)).wrap().selectable(true));
                        });
                    }
                    if let Some((m, is_err)) = self.msg.clone() {
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(RichText::new(m).size(12.5).color(if is_err { p.danger } else { p.muted_fg })).selectable(true));
                            if style::icon_button(ui, crate::icons::Icon::X, t.cancel).clicked() {
                                self.msg = None;
                            }
                        });
                    }
                    ui.add_space(16.0);
                    self.body(ui, t, &p, &mut actions);
                });
            });
        });
        for a in actions {
            self.apply(a, t, rt, state, ui.ctx());
        }
        self.dialogs(ui.ctx(), t, rt, state);
    }

    /// Title, subtitle, the List/Calendar switch and "New task".
    fn header(&mut self, ui: &mut egui::Ui, t: &AutoTr) {
        let mut open_new = false;
        let mut chosen_view = None;
        let view_now = self.view;
        style::page_header(ui, crate::icons::Icon::ZAP, t.title, Some(t.subtitle), |ui| {
            if style::primary_button(ui, Some(crate::icons::Icon::PLUS), t.new_task).clicked() {
                open_new = true;
            }
            ui.add_space(8.0);
            let views = [View::List, View::Calendar];
            let current = views.iter().position(|v| *v == view_now).unwrap_or(0);
            if let Some(i) = style::segmented(ui, "auto-view", &[t.view_list, t.view_calendar], current) {
                chosen_view = Some(views[i]);
            }
        });
        if open_new {
            self.form = Some(JobForm::new());
        }
        if let Some(v) = chosen_view {
            self.view = v;
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, t: &AutoTr, p: &Palette, actions: &mut Vec<Action>) {
        {
            match self.view {
                View::List => {
                    self.jobs_section(ui, t, p, actions);
                    self.triggers_section(ui, t, p, actions);
                    self.heartbeat_section(ui, t, p, actions);
                    ui.add_space(12.0);
                }
                View::Calendar => {
                    style::card(ui, |ui| {
                        ui.add_space(8.0);
                        self.calendar.ui(ui, t, &self.data.jobs, self.generation);
                        ui.add_space(8.0);
                    });
                }
            }
        }
    }

    /// Picks up results of background work (model draft, heartbeat run).
    fn poll_background(&mut self, t: &AutoTr) {
        let draft = self.draft_result.lock().unwrap().take();
        if let Some(res) = draft {
            self.drafting = false;
            match res {
                Ok(d) => {
                    self.form = Some(JobForm::from_draft(&d));
                    self.msg = None;
                }
                Err(e) => self.error(t.draft_failed.replace("{e}", &e)),
            }
        }
        let hb = self.hb_result.lock().unwrap().take();
        if let Some(r) = hb {
            self.hb_running = false;
            self.hb_last = Some(r);
        }
    }

    fn describe_row(&mut self, ui: &mut egui::Ui, t: &AutoTr, rt: &Runtime, state: &Arc<AppState>) {
        let p = style::palette(ui);
        egui::Frame::new()
            .fill(p.card)
            .stroke(egui::Stroke::new(1.0, p.border))
            .corner_radius(16.0)
            .shadow(egui::Shadow { offset: [0, 3], blur: 12, spread: 0, color: p.shadow })
            .inner_margin(egui::Margin { left: 14, right: 8, top: 8, bottom: 8 })
            .show(ui, |ui| {
            ui.horizontal(|ui| {
                crate::icons::show(ui, crate::icons::Icon::SPARKLES, 16.0, p.accent);
                ui.add_space(4.0);
                let w = (ui.available_width() - 150.0).max(200.0);
                let edit = ui.add_enabled(
                    !self.drafting,
                    crate::style::line_edit(&mut self.describe).hint_text(t.describe_hint).frame(egui::Frame::NONE).desired_width(w).font(egui::FontId::proportional(14.0)),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if self.drafting {
                    crate::style::spinner(ui, 14.0);
                    ui.label(RichText::new(t.drafting).small().weak());
                } else {
                    let ready = !self.describe.trim().is_empty();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let clicked = if ready {
                            style::primary_button(ui, Some(crate::icons::Icon::SPARKLES), t.draft).clicked()
                        } else {
                            style::pill_with(ui, Some(crate::icons::Icon::SPARKLES), t.draft, true, false).clicked()
                        };
                        if (clicked || enter) && ready {
                            self.start_draft(rt, state, ui.ctx());
                        }
                    });
                }
            });
        });
    }

    /// Asks the model for a draft in the background.
    fn start_draft(&mut self, rt: &Runtime, state: &Arc<AppState>, ctx: &egui::Context) {
        self.drafting = true;
        self.msg = None;
        let text = self.describe.trim().to_string();
        let st = state.clone();
        let out = self.draft_result.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let res = cron_jobs::draft_from_description(&st, &text).await;
            *out.lock().unwrap() = Some(res);
            ctx.request_repaint();
        });
    }

    // ------------------------------------------------------------- list view

    fn jobs_section(&mut self, ui: &mut egui::Ui, t: &AutoTr, p: &Palette, actions: &mut Vec<Action>) {
        let n_all = self.data.jobs.len();
        let filter = std::cell::Cell::new(self.filter);
        let counts: Vec<(Filter, &str, usize)> = [(Filter::All, t.filter_all), (Filter::Active, t.filter_active), (Filter::Paused, t.filter_paused), (Filter::Failed, t.filter_failed)]
            .into_iter()
            .map(|(f, l)| (f, l, self.data.jobs.iter().filter(|j| f.keeps(j)).count()))
            .collect();
        style::section(
            ui,
            t.tasks,
            Some(n_all),
            None,
            |ui| {
                if n_all > 0 {
                    let labels: Vec<String> = counts.iter().map(|(_, l, n)| format!("{l} {n}")).collect();
                    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                    let current = counts.iter().position(|(f, _, _)| *f == filter.get()).unwrap_or(0);
                    if let Some(i) = style::segmented(ui, "auto-filter", &refs, current) {
                        filter.set(counts[i].0);
                    }
                }
            },
            |ui| {
                let jobs = &self.data.jobs;
                if jobs.is_empty() {
                    style::empty_state(ui, crate::icons::Icon::CALENDAR, t.no_tasks);
                    return;
                }
                let shown: Vec<&CronJobItem> = jobs.iter().filter(|j| filter.get().keeps(j)).collect();
                if shown.is_empty() {
                    style::empty_state(ui, crate::icons::Icon::SEARCH, t.no_match);
                }
                for job in shown {
                    job_row(ui, t, p, &self.data, job, actions);
                }
            },
        );
        self.filter = filter.get();
    }

    fn triggers_section(&mut self, ui: &mut egui::Ui, t: &AutoTr, p: &Palette, actions: &mut Vec<Action>) {
        let n = self.data.triggers.len();
        style::section(ui, t.triggers, Some(n), Some(t.triggers_help), |_| {}, |ui| self.triggers_body(ui, t, p, actions));
    }

    fn triggers_body(&mut self, ui: &mut egui::Ui, t: &AutoTr, p: &Palette, actions: &mut Vec<Action>) {
        if self.data.triggers.is_empty() {
            style::empty_state(ui, crate::icons::Icon::ZAP, t.no_triggers);
        }
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "punibot.exe".into());
        for tr in &self.data.triggers {
            let color = if !tr.enabled {
                p.muted_fg
            } else {
                match tr.last_status.as_deref() {
                    Some("error") => p.danger,
                    Some("ok") => p.ok,
                    _ => p.link,
                }
            };
            let mut tail = format!("   {} · {}", tr.id, self.data.chat_label(&tr.session_key));
            if !tr.enabled {
                tail.push_str(&format!(" · {}", t.disabled));
            }
            crate::style::collapsing(row_title(&tr.name, &tail, color, p)).id_salt(("auto-trig", &tr.id)).show(ui, |ui| {
                let line = format!("\"{exe}\" trigger {} \"message\"", tr.id);
                // The command, wrapped to the row width (the exe path is long).
                egui::Frame::new().fill(p.secondary).corner_radius(6.0).inner_margin(egui::Margin::symmetric(8, 4)).show(ui, |ui| {
                    ui.set_max_width(ui.available_width() - 20.0);
                    ui.add(egui::Label::new(RichText::new(&line).monospace().size(12.0)).wrap().selectable(true));
                });
                if let Some(at) = tr.last_run_at_ms {
                    let st = tr.last_status.as_deref().map(|s| status_word(t, s)).unwrap_or("");
                    ui.label(RichText::new(format!("{}: {} · {st}", t.last_run, when_words(t, at))).small().weak());
                }
                if let Some(e) = &tr.last_error {
                    ui.label(RichText::new(e).small().color(p.danger));
                }
                ui.horizontal(|ui| {
                    let copied = self.copied.as_ref().is_some_and(|(id, at)| id == &tr.id && at.elapsed() < Duration::from_secs(2));
                    use crate::icons::Icon;
                    if style::row_action(ui, if copied { Icon::CHECK } else { Icon::COPY }, if copied { t.copied } else { t.copy }, false).clicked() {
                        ui.ctx().copy_text(line.clone());
                        self.copied = Some((tr.id.clone(), Instant::now()));
                    }
                    if style::row_action(ui, if tr.enabled { Icon::STOP } else { Icon::PLAY }, if tr.enabled { t.disable } else { t.enable }, false).clicked() {
                        actions.push(Action::TriggerEnabled(tr.id.clone(), !tr.enabled));
                    }
                    if style::row_action(ui, Icon::MESSAGE, t.open_chat, false).clicked() {
                        actions.push(Action::OpenChat(tr.session_key.clone()));
                    }
                    if style::row_action(ui, Icon::TRASH, t.delete, true).clicked() {
                        actions.push(Action::AskDelete(Pending::Trigger { id: tr.id.clone(), name: tr.name.clone() }));
                    }
                });
            });
        }
        // Create a trigger for one of the chats.
        ui.add_space(6.0);
        let line = ui.available_rect_before_wrap();
        ui.painter().hline(line.x_range(), line.top(), egui::Stroke::new(1.0, p.border));
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(t.new_trigger).size(13.0).color(p.muted_fg));
            ui.add(crate::style::line_edit(&mut self.trigger_name).hint_text(t.trigger_name_hint).desired_width(220.0));
            let label = self.trigger_chat.as_deref().map(|k| self.data.chat_label(k)).unwrap_or_else(|| t.pick_chat.to_string());
            crate::style::combo("auto-trig-chat").width(240.0).selected_text(label).show_ui(ui, |ui| {
                if self.data.chats.is_empty() {
                    ui.label(RichText::new(t.no_chats).small().weak());
                }
                for (k, l) in &self.data.chats {
                    crate::style::menu_value(ui, &mut self.trigger_chat, Some(k.clone()), l);
                }
            });
            let ready = !self.trigger_name.trim().is_empty() && self.trigger_chat.is_some();
            if ready {
                if style::primary_button(ui, Some(crate::icons::Icon::PLUS), t.add).clicked() {
                    actions.push(Action::CreateTrigger);
                }
            } else {
                ui.add_enabled(false, egui::Button::new(t.add));
            }
        });
    }

    fn heartbeat_section(&mut self, ui: &mut egui::Ui, t: &AutoTr, p: &Palette, actions: &mut Vec<Action>) {
        let hb = self.data.cfg.gateway.heartbeat.clone();
        let (state_text, short, fg, bg) = if self.data.hb_active {
            (t.hb_active, t.hb_state_active, p.ok, p.ok.gamma_multiply(0.14))
        } else {
            (t.hb_idle, t.hb_state_idle, p.muted_fg, p.secondary)
        };
        style::section(
            ui,
            t.heartbeat,
            None,
            Some(t.heartbeat_help),
            |ui| {
                style::badge(ui, short, fg, bg).on_hover_text(state_text);
            },
            |ui| self.heartbeat_body(ui, t, p, actions, hb),
        );
    }

    fn heartbeat_body(&mut self, ui: &mut egui::Ui, t: &AutoTr, p: &Palette, actions: &mut Vec<Action>, hb: punibot_core::config::HeartbeatConfig) {
        {
            ui.horizontal(|ui| {
                let mut on = hb.enabled;
                if crate::style::check(ui, &mut on, t.hb_enabled).changed() {
                    actions.push(Action::HbEnabled(on));
                }
                ui.add_space(16.0);
                ui.label(t.hb_interval);
                // (The field sets nothing any more in the frame in which it is let
                // go: the stored minutes would be there again, and be saved.)
                let mut minutes = self.hb_dragged.unwrap_or((hb.interval_s / 60).max(1));
                let resp = ui.add_enabled(hb.enabled, egui::DragValue::new(&mut minutes).range(1..=1440));
                self.hb_dragged = resp.dragged().then_some(minutes);
                // Save when a value was typed or a drag ended, not on every drag step.
                if (resp.changed() && !resp.dragged()) || resp.drag_stopped() {
                    actions.push(Action::HbInterval(minutes));
                }
            });
            if !self.data.hb_active {
                ui.add(egui::Label::new(RichText::new(t.hb_idle).size(12.5).color(p.muted_fg)).wrap());
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if style::pill_with(ui, Some(crate::icons::Icon::FILE_TEXT), t.hb_open, true, false).clicked() {
                    actions.push(Action::HbOpen);
                }
                if self.hb_running {
                    crate::style::spinner(ui, 14.0);
                    ui.label(RichText::new(t.hb_running).small().weak());
                } else if self.data.hb_active {
                    if style::pill_with(ui, Some(crate::icons::Icon::PLAY), t.run_now, true, false).clicked() {
                        actions.push(Action::HbRun);
                    }
                } else {
                    ui.add_enabled(false, egui::Button::new(t.run_now));
                }
            });
            if let Some(r) = &self.hb_last {
                ui.label(RichText::new(t.hb_result.replace("{r}", r)).size(12.5).color(p.muted_fg));
            }
        }
    }

    // --------------------------------------------------------------- actions

    fn apply(&mut self, a: Action, t: &AutoTr, rt: &Runtime, state: &Arc<AppState>, ctx: &egui::Context) {
        let cfg = self.data.cfg.clone();
        let ws = self.data.workspace.clone();
        match a {
            Action::RunNow(job) => {
                self.info(t.started.replace("{name}", &job.name));
                let st = state.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    cron_jobs::trigger_job_now(st, job).await;
                    ctx.request_repaint();
                });
                // `trigger_job_now` marks the job running right away; reload soon.
                self.loaded_at = None;
            }
            Action::SetEnabled(id, on) => {
                if let Err(e) = cron_jobs::set_job_enabled(&cfg, &id, on) {
                    self.error(e);
                }
                self.refresh(rt, state, true);
            }
            Action::Edit(job) => self.form = Some(JobForm::from_job(&job)),
            Action::AskDelete(p) => self.confirm = Some(p),
            Action::OpenChat(key) => self.open_chat = Some(key),
            Action::TriggerEnabled(id, on) => {
                automation::set_trigger_enabled(&ws, &id, on);
                self.refresh(rt, state, true);
            }
            Action::CreateTrigger => {
                if let Some(chat) = self.trigger_chat.clone() {
                    match automation::create_trigger(&ws, &self.trigger_name, &chat) {
                        Ok(tr) => {
                            self.info(format!("{} · {}", tr.name, tr.id));
                            self.trigger_name.clear();
                        }
                        Err(e) => self.error(e),
                    }
                    self.refresh(rt, state, true);
                }
            }
            Action::HbEnabled(on) => self.save_heartbeat(rt, state, |h| h.enabled = on),
            Action::HbInterval(min) => self.save_heartbeat(rt, state, |h| h.interval_s = min.max(1) * 60),
            Action::HbOpen => platform::open(&automation::heartbeat_file(&ws).to_string_lossy()),
            Action::HbRun => {
                self.hb_running = true;
                self.hb_last = None;
                let st = state.clone();
                let out = self.hb_result.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let r = automation::heartbeat_tick(&st).await;
                    *out.lock().unwrap() = Some(r);
                    ctx.request_repaint();
                });
            }
        }
    }

    /// Changes `gateway.heartbeat` in the live config and saves it. The
    /// heartbeat loop reads the config each time, so it applies at once.
    fn save_heartbeat(&mut self, rt: &Runtime, state: &Arc<AppState>, f: impl FnOnce(&mut punibot_core::config::HeartbeatConfig)) {
        let res = rt.block_on(async {
            let mut c = state.config.write().await;
            f(&mut c.gateway.heartbeat);
            save_config(&c).map_err(|e| e.to_string())
        });
        if let Err(e) = res {
            self.error(e);
        }
        self.refresh(rt, state, true);
    }

    // --------------------------------------------------------------- dialogs

    fn dialogs(&mut self, ctx: &egui::Context, t: &AutoTr, rt: &Runtime, state: &Arc<AppState>) {
        if let Some(mut form) = self.form.take() {
            let mut keep = true;
            let mut save = false;
            style::modal(ctx, "auto-form").show(ctx, |ui| {
                ui.set_width(560.0);
                style::dialog_title(ui, if form.editing.is_some() { t.form_edit } else { t.form_new }, None);
                if form.from_draft {
                    let p = style::palette(ui);
                    egui::Frame::new().fill(p.accent_soft).corner_radius(8.0).inner_margin(egui::Margin::symmetric(10, 7)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            crate::icons::show(ui, crate::icons::Icon::SPARKLES, 16.0, p.accent);
                            ui.add(egui::Label::new(RichText::new(t.draft_review).size(12.5).color(p.fg)).wrap());
                        });
                    });
                    ui.add_space(6.0);
                }
                ui.add_space(6.0);
                form.ui(ui, t, &self.data.chats);
                if let Some(e) = &form.error {
                    ui.label(RichText::new(e).small().color(style::palette(ui).danger));
                }
                style::dialog_footer(ui, |ui| {
                    let label = if form.editing.is_some() { t.save } else { t.create };
                    if style::primary_button(ui, Some(crate::icons::Icon::CHECK), label).clicked() {
                        save = true;
                    }
                    if style::secondary_button(ui, None, t.cancel).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        keep = false;
                    }
                });
            });
            if save {
                match form.validate(t) {
                    Ok(spec) => {
                        let cfg = &self.data.cfg;
                        let (name, message) = (form.name.trim().to_string(), form.message.trim().to_string());
                        let res = match &form.editing {
                            Some(id) => cron_jobs::update_job(cfg, id, name.clone(), message, spec, form.target.clone()).map(|_| t.saved.to_string()),
                            None => {
                                let once = spec.kind == "at";
                                cron_jobs::add_job(cfg, name.clone(), message, spec, form.target.clone(), once).map(|_| t.created.replace("{name}", &name))
                            }
                        };
                        match res {
                            Ok(m) => {
                                if form.from_draft {
                                    self.describe.clear();
                                }
                                self.info(m);
                                keep = false;
                                self.refresh(rt, state, true);
                            }
                            Err(e) => form.error = Some(e),
                        }
                    }
                    Err(e) => form.error = Some(e),
                }
            }
            if keep {
                self.form = Some(form);
            }
        }

        if let Some(pending) = self.confirm.clone() {
            let (text, id, is_job) = match &pending {
                Pending::Job { id, name } => (t.delete_task_confirm.replace("{name}", name), id.clone(), true),
                Pending::Trigger { id, name } => (t.delete_trigger_confirm.replace("{name}", name), id.clone(), false),
            };
            style::modal(ctx, "auto-delete").show(ctx, |ui| {
                ui.set_width(400.0);
                style::dialog_title(ui, t.delete, Some(&text));
                style::dialog_footer(ui, |ui| {
                    if style::danger_button(ui, Some(crate::icons::Icon::TRASH), t.delete).clicked() {
                        if is_job {
                            if let Err(e) = cron_jobs::remove_job(&self.data.cfg, &id) {
                                self.error(e);
                            }
                        } else {
                            automation::delete_trigger(&self.data.workspace, &id);
                        }
                        self.confirm = None;
                    }
                    if style::secondary_button(ui, None, t.cancel).clicked() {
                        self.confirm = None;
                    }
                });
            });
            // Escape cancels. (`should_close` would also see the click that
            // opened the dialog as a click outside it.)
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.confirm = None;
            }
            if self.confirm.is_none() {
                self.refresh(rt, state, true);
            }
        }
    }
}

/// How a cron schedule takes a day of the month and a weekday together: few can
/// tell from the expression, and a job made up to version 0.7.2 wants both.
fn days_words(t: &AutoTr, s: &CronScheduleSpec) -> String {
    match cron_jobs::needs_both_days(s) {
        Some(true) => format!(" · {}", t.w_both_days),
        Some(false) => format!(" · {}", t.w_either_day),
        None => String::new(),
    }
}

/// "● name   details" as a collapsing-row title.
fn row_title(name: &str, tail: &str, dot: Color32, p: &Palette) -> LayoutJob {
    let mut job = LayoutJob::default();
    let fmt = |c: Color32| TextFormat { color: c, font_id: FontId::proportional(14.0), ..Default::default() };
    job.append("● ", 0.0, fmt(dot));
    job.append(name, 0.0, fmt(p.fg));
    job.append(tail, 0.0, fmt(p.muted_fg));
    job
}

/// One scheduled job: a collapsing row with details, actions and history.
fn job_row(ui: &mut egui::Ui, t: &AutoTr, p: &Palette, data: &Data, job: &CronJobItem, actions: &mut Vec<Action>) {
    let retry = job.next_run_at_ms.filter(|_| job.enabled && job.retries > 0);
    let (status, color) = if job.running {
        (t.status_running.to_string(), p.link)
    } else if job.paused_by_failure {
        (t.paused_failed.replace("{n}", &job.failures.to_string()), p.danger)
    } else if !job.enabled {
        (t.status_paused.to_string(), p.muted_fg)
    } else if let Some(at) = retry {
        (t.status_retry.replace("{t}", &when_words(t, at)).replace("{n}", &job.retries.to_string()), p.warn)
    } else {
        match job.last_status.as_deref() {
            Some(s @ ("error" | "interrupted")) => (status_word(t, s).to_string(), p.danger),
            Some(s @ ("ok" | "quiet" | "nothing")) => (status_word(t, s).to_string(), p.ok),
            Some(s) => (status_word(t, s).to_string(), p.warn),
            None => (t.status_never.to_string(), p.muted_fg),
        }
    };
    let next = match job.next_run_at_ms {
        Some(n) if job.enabled => format!("{} {}", t.next_run, when_words(t, n)),
        _ => format!("{} {}", t.next_run, t.no_next),
    };
    let tail = format!("   {} · {next} · {status}", schedule_words(t, &job.schedule));
    crate::style::collapsing(row_title(&job.name, &tail, color, p)).id_salt(("auto-job", &job.id)).show(ui, |ui| {
        egui::Frame::new().fill(p.secondary).corner_radius(8.0).inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width() - 20.0);
            ui.add(egui::Label::new(job.message.as_str()).wrap().selectable(true));
        });
        ui.add_space(2.0);
        let chat_key = job.session_key.clone().or_else(|| job.run_history.iter().rev().find_map(|r| r.session_key.clone()));
        egui::Grid::new(("auto-job-grid", &job.id)).num_columns(2).spacing([12.0, 2.0]).min_row_height(18.0).show(ui, |ui| {
            let weak = |s: &str| RichText::new(s.to_string()).small().weak();
            ui.label(weak(t.schedule));
            let mut words = schedule_words(t, &job.schedule) + &days_words(t, &job.schedule);
            if job.delete_after_run {
                words.push_str(&format!(" · {}", t.one_shot));
            }
            ui.label(RichText::new(words).small());
            ui.end_row();
            ui.label(weak(t.next_run));
            ui.label(RichText::new(match job.next_run_at_ms {
                Some(n) if job.enabled => fmt_local(n),
                _ => t.no_next.to_string(),
            }).small());
            ui.end_row();
            ui.label(weak(t.last_run));
            match job.last_run_at_ms {
                Some(at) => {
                    let st = job.last_status.as_deref().map(|s| status_word(t, s)).unwrap_or(t.status_running);
                    ui.label(RichText::new(format!("{} · {st}", fmt_local(at))).small());
                }
                None => {
                    ui.label(RichText::new(t.status_never).small());
                }
            }
            ui.end_row();
            if let Some(command) = &job.check {
                ui.label(weak(t.check));
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(RichText::new(command).small().monospace()).wrap().selectable(true));
                    if job.only_on_change {
                        ui.label(weak(t.check_change));
                    }
                });
                ui.end_row();
            }
            ui.label(weak(t.chat));
            ui.label(RichText::new(match &job.session_key {
                Some(k) => data.chat_label(k),
                None => t.own_chat.to_string(),
            }).small());
            ui.end_row();
        });
        if let Some(e) = &job.last_error {
            ui.add(egui::Label::new(RichText::new(e).small().color(p.danger)).selectable(true));
        }
        ui.horizontal(|ui| {
            use crate::icons::Icon;
            if ui.add_enabled_ui(!job.running, |ui| style::row_action(ui, Icon::PLAY, t.run_now, false)).inner.clicked() {
                actions.push(Action::RunNow(job.clone()));
            }
            if style::row_action(ui, if job.enabled { Icon::STOP } else { Icon::PLAY }, if job.enabled { t.pause } else { t.resume }, false).clicked() {
                actions.push(Action::SetEnabled(job.id.clone(), !job.enabled));
            }
            if style::row_action(ui, Icon::PENCIL, t.edit, false).clicked() {
                actions.push(Action::Edit(job.clone()));
            }
            if let Some(k) = &chat_key {
                if style::row_action(ui, Icon::MESSAGE, t.open_chat, false).clicked() {
                    actions.push(Action::OpenChat(k.clone()));
                }
            }
            if style::row_action(ui, Icon::TRASH, t.delete, true).clicked() {
                actions.push(Action::AskDelete(Pending::Job { id: job.id.clone(), name: job.name.clone() }));
            }
        });
        crate::style::collapsing(t.history.replace("{n}", &job.run_history.len().to_string())).id_salt(("auto-hist", &job.id)).show(ui, |ui| {
            if job.run_history.is_empty() {
                ui.label(RichText::new(t.no_history).small().weak());
            }
            egui::Grid::new(("auto-hist-grid", &job.id)).num_columns(5).spacing([10.0, 2.0]).min_row_height(18.0).show(ui, |ui| {
                for r in job.run_history.iter().rev() {
                    style::dot(ui, automations_calendar::status_color(p, Some(&r.status)));
                    ui.label(RichText::new(fmt_local(r.run_at_ms)).small().monospace());
                    ui.label(RichText::new(status_word(t, &r.status)).small());
                    ui.label(RichText::new(format!("{:.1} s", r.duration_ms as f64 / 1000.0)).small().weak());
                    ui.label(RichText::new(r.error.as_deref().unwrap_or("")).small().color(p.danger));
                    ui.end_row();
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers that are drawn, and where.
    fn numbers(shape: &egui::Shape, out: &mut Vec<(u32, egui::Pos2)>) {
        match shape {
            egui::Shape::Vec(all) => all.iter().for_each(|s| numbers(s, out)),
            egui::Shape::Text(t) => {
                if let Ok(n) = t.galley.text().parse() {
                    out.push((n, t.pos + t.galley.rect.center().to_vec2()));
                }
            }
            _ => {}
        }
    }

    /// The minutes of the heartbeat were dragged and let go: the old ones were saved.
    #[test]
    fn a_dragged_interval_is_saved_once_when_it_is_let_go() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        let mut hb = punibot_core::config::HeartbeatConfig { interval_s: 30 * 60, ..Default::default() };
        let mut page = AutomationsPage::default();
        let mut saved: Vec<u32> = Vec::new();
        let mut frame = |events: Vec<egui::Event>| -> (u32, egui::Pos2, usize) {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 400.0));
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let mut actions: Vec<Action> = Vec::new();
            let mut drawn = ctx.run_ui(input, |ui| {
                let p = style::palette(ui);
                page.heartbeat_body(ui, AutoTr::get(&Lang::En), p, &mut actions, hb.clone());
            });
            drawn.textures_delta.clear();
            for a in actions {
                if let Action::HbInterval(minutes) = a {
                    saved.push(minutes);
                    hb.interval_s = minutes * 60;
                }
            }
            let mut found = Vec::new();
            drawn.shapes.iter().for_each(|s| numbers(&s.shape, &mut found));
            let (n, at) = found.first().copied().unwrap_or_default();
            (n, at, saved.len())
        };
        let press = |at: egui::Pos2, pressed: bool| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        frame(vec![]);
        let (n, at, _) = frame(vec![]);
        assert_eq!(n, 30);
        frame(vec![egui::Event::PointerMoved(at)]);
        frame(vec![press(at, true)]);
        for dx in [20.0, 40.0, 60.0] {
            assert_eq!(frame(vec![egui::Event::PointerMoved(at + egui::vec2(dx, 0.0))]).2, 0, "not at every step");
        }
        let (shown, _, _) = frame(vec![]);
        assert!(shown > 30, "{shown}");
        assert_eq!(frame(vec![press(at + egui::vec2(60.0, 0.0), false)]).2, 1);
        let (n, _, times) = frame(vec![]);
        assert_eq!((n, times), (shown, 1), "it stays there");
        assert_eq!(saved, [shown]);
    }

    #[test]
    fn a_cron_job_says_how_its_two_days_go_together() {
        let words = |expr: &str, both_days: bool| days_words(&AutoTr::EN, &CronScheduleSpec { kind: "cron".into(), expr: Some(expr.into()), both_days, ..Default::default() });
        assert!(words("0 9 1,15 * 1", false).contains("the day of the month or the weekday"));
        assert!(words("0 9 1,15 * 1", true).contains("both") && words("0 9 */2 * 1", false).contains("both"));
        assert_eq!(words("0 9 1 * *", true) + &words("30 8 * * 1-5", false), "");
        assert_eq!(days_words(&AutoTr::EN, &CronScheduleSpec { kind: "every".into(), every_ms: Some(60_000), ..Default::default() }), "");
    }
}
