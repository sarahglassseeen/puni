//! The "PUNI Crew" page (main area, opened from the sidebar):
//! manages the native PUNI Crew runtime, Radar CLI detection (with first-class
//! Aizen quick install), 1-click Squad Blueprints & Arena Council, single
//! member launches, live terminal screen viewing/messaging, and SSH Remote Nodes.
//!
//! All subprocess calls, config updates, CLI scans, screen reads, and runtime
//! downloads run asynchronously on `Runtime` via `rt.spawn` and report results
//! through shared `Arc<Mutex<...>>` slots — the UI thread never blocks on
//! `rt.block_on`.

use eframe::egui::{self, Color32, RichText, Stroke};
use punibot_core::config::save_config;
use punibot_core::crew::{
    self, Blueprint, CliPresence, CrewMember, CrewStatus, RemoteNode, RuntimeInfo, Settings,
};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Lang;
use crate::icons::{self, Icon};
use crate::style::{self, Palette};

crate::tr_table! {
    pub struct CrewTr ("crew") {
        title: "PUNI Crew", "PUNI Crew";
        subtitle: "Điều phối nhiều CLI lập trình song song, quét Radar CLI, chạy Đội hình 1 chạm, Hội đồng Arena và mạng đa máy SSH.", "Orchestrate multiple coding CLIs in parallel, scan installed CLIs with Radar, launch 1-click Squads, Arena Council, and SSH remote nodes.";
        refresh: "Làm mới", "Refresh";
        refreshing: "Đang kiểm tra…", "Checking…";
        close: "Đóng", "Close";
        copy: "Sao chép", "Copy";
        copied: "Đã sao chép", "Copied";

        // Section 1: Status & Radar CLI
        sec_status: "Trạng thái PUNI Crew & Radar CLI", "Status & CLI Radar";
        sec_status_help: "Quản lý bộ chạy nền PUNI Crew và phát hiện nhanh các CLI lập trình đã cài trên máy (hỗ trợ hạng nhất Aizen).", "Manage the PUNI Crew runtime engine and detect installed coding CLIs on this machine (first-class Aizen support).";
        badge_ready: "Sẵn sàng", "Ready";
        badge_missing: "Chưa cài", "Not installed";
        badge_engine_on: "Đang hoạt động", "Running";
        badge_engine_idle: "Chờ lệnh", "Idle";
        version_label: "Phiên bản", "Version";
        source_label: "Bộ chạy", "Runtime";
        home_label: "Thư mục dữ liệu", "Data home";
        tech_details: "Chi tiết kỹ thuật", "Technical details";
        members_count_label: "Thành viên", "Members";
        enable_toggle: "Bật PUNI Crew", "Enable PUNI Crew";
        saving_toggle: "Đang lưu cấu hình…", "Saving setting…";
        enabled_msg: "Đã bật PUNI Crew.", "Enabled PUNI Crew.";
        disabled_msg: "Đã tắt PUNI Crew.", "Disabled PUNI Crew.";
        install_runtime_btn: "Cài bộ chạy Crew", "Install Crew runtime";
        installing_runtime: "Đang tải & cài bộ chạy Crew…", "Downloading & installing Crew runtime…";
        installed_runtime_msg: "Đã cài bộ chạy PUNI Crew {v}.", "Installed PUNI Crew runtime {v}.";
        radar_label: "Radar CLI", "CLI Radar";
        radar_scanning: "Đang quét các CLI…", "Scanning CLIs…";
        radar_installed_tip: "Đã cài: {p}", "Installed: {p}";
        radar_missing_tip: "Chưa tìm thấy trên PATH", "Not found on PATH";
        install_aizen_btn: "Cài nhanh Aizen", "Quick-install Aizen";
        installing_aizen: "Đang cài Aizen…", "Installing Aizen…";
        installed_aizen_msg: "Đã cài Aizen thành công: {p}", "Installed Aizen: {p}";
        aizen_featured: "hạng nhất", "first-class";

        // Section 2: 1-click Squads & Arena Council
        sec_squads: "Đội hình 1 chạm & Hội đồng Arena", "1-Click Squads & Arena Council";
        sec_squads_help: "Nhập nhiệm vụ chung một lần rồi khởi chạy ngay đội hình hoặc giao AI tự điều phối, chấm điểm và gộp kết quả.", "Enter a shared task once to launch a squad immediately or hand orchestration, judging, and merging to the AI.";
        squad_task_label: "Nhiệm vụ chung", "Shared task";
        squad_task_hint: "Nhập nhiệm vụ cho cả đội…", "Describe the task for the whole crew…";
        squad_workdir_note: "Thư mục áp dụng:", "Target folder:";
        squad_modes_hint: "Mở ngay: chạy trực tiếp (0 token AI) · Giao AI điều phối: PUNI tự theo dõi & tổng hợp · Hội đồng Arena: 2–3 AI cùng làm rồi chấm & gộp.", "Launch now: runs directly (0 AI tokens) · Delegate to AI: PUNI monitors & summarizes · Arena Council: 2–3 AIs solve, score & merge.";
        squad_need_task: "Nhập nhiệm vụ ở ô phía trên trước.", "Enter a task in the box above first.";
        squad_need_runtime: "Cài bộ chạy Crew trước khi mở trực tiếp.", "Install the Crew runtime before launching directly.";
        squad_auto_picks: "Tự chọn:", "Auto-pick:";
        squad_no_cli_detected: "Chưa phát hiện CLI đã cài", "No installed CLIs detected";
        squad_launch_now: "Mở ngay", "Launch now";
        squad_delegate_ai: "AI điều phối", "AI orchestrate";
        squad_arena_ai: "Chạy Hội đồng AI", "Run Arena AI";
        squad_launching: "Đang mở đội hình…", "Launching squad…";
        squad_launched_msg: "Đã mở đội hình: {m}", "Launched squad: {m}";

        bp_build_review_title: "Code + Review", "Build + Review";
        bp_build_review_desc: "1 AI tập trung viết code, 1 AI độc lập phản biện lỗi và kiểm tra chất lượng.", "One AI builds the change while a second reviews bugs and quality independently.";
        bp_parallel_title: "Song song 2 Worktree", "Parallel 2 Worktrees";
        bp_parallel_desc: "Chạy 2 thành viên trên 2 nhánh git worktree riêng biệt, không giẫm chân sửa cùng file.", "Run two members in isolated git worktrees so parallel edits never collide.";
        bp_arena_title: "Hội đồng Arena", "Arena Council";
        bp_arena_desc: "2–3 AI cùng giải một bài toán, AI điều phối chấm điểm từng bản và gộp phương án tốt nhất.", "2–3 AIs tackle the same task while the coordinator scores and merges the best parts.";

        // Section 3: Launch single member
        sec_launch: "Khởi chạy thành viên lẻ", "Launch Single Member";
        sec_launch_help: "Tạo một phiên CLI độc lập (có thể tách nhánh git worktree hoặc chạy trên máy SSH từ xa).", "Start an individual CLI session (optionally in a git worktree or on a remote SSH node).";
        cli_label: "CLI", "CLI";
        cli_installed_tag: "đã cài", "installed";
        cli_missing_tag: "chưa cài", "missing";
        name_label: "Tên (tuỳ chọn)", "Name (optional)";
        name_hint: "vd. backend-api", "e.g. backend-api";
        workdir_label: "Thư mục làm việc", "Working directory";
        workdir_hint: "Để trống = mặc định", "Empty = default";
        worktree_label: "Nhánh worktree (tuỳ chọn)", "Git worktree (optional)";
        worktree_hint: "vd. feat/login", "e.g. feat/login";
        node_label: "Máy SSH (tuỳ chọn)", "SSH node (optional)";
        node_hint: "vd. vps-1", "e.g. vps-1";
        node_local: "Máy này", "Local";
        launch_btn: "Khởi chạy", "Launch";
        launching: "Đang khởi chạy…", "Launching…";
        launched_msg: "Đã khởi chạy: {m}", "Launched: {m}";
        need_install_hint: "Cần cài bộ chạy Crew trước khi khởi chạy thành viên.", "Install the Crew runtime before launching members.";

        // Section 4: Active members & live terminal
        sec_members: "Thành viên đang chạy & Màn hình trực tiếp", "Active Members & Live Terminal";
        sec_members_help: "Theo dõi trạng thái từng thành viên, mở màn hình terminal trực tiếp và gửi tin nhắn hoặc lệnh ngay tại đây.", "Monitor running or stopped members, inspect their live terminal output, and send messages or commands inline.";
        filter_local: "Máy này", "Local";
        filter_all: "Tất cả", "All";
        stop_all: "Dừng tất cả", "Stop all";
        no_members: "Chưa có thành viên nào.", "No crew members yet.";
        state_running: "đang chạy", "running";
        state_stopped: "đã dừng", "stopped";
        btn_screen: "Màn hình", "Screen";
        btn_stop: "Dừng", "Stop";
        btn_resume: "Tiếp tục", "Resume";
        stopped_msg: "Đã dừng: {m}", "Stopped: {m}";
        stopped_all_msg: "Đã gửi lệnh dừng tất cả thành viên.", "Sent stop command for all members.";
        resumed_msg: "Đã tiếp tục: {m}", "Resumed: {m}";
        screen_title: "Màn hình trực tiếp", "Live terminal";
        screen_loading: "Đang đọc màn hình…", "Reading screen…";
        screen_empty: "(Màn hình đang trống)", "(Screen is empty)";
        screen_auto_tip: "Tự làm mới mỗi 2 giây khi đang chạy", "Auto-refreshes every 2s while running";
        input_hint: "Nhập tin nhắn hoặc lệnh cho thành viên…", "Enter a message or command for the member…";
        send_msg_btn: "Gửi tin nhắn", "Send message";
        type_enter_btn: "Gõ lệnh + Enter", "Type + Enter";
        sent_msg: "Đã gửi tin nhắn tới {target}.", "Sent message to {target}.";
        typed_msg: "Đã gõ lệnh tới {target}.", "Typed command to {target}.";

        // Section 5: SSH remote nodes
        sec_nodes: "Mạng đa máy SSH", "SSH Remote Nodes";
        sec_nodes_help: "Kết nối các máy từ xa qua SSH để chạy và điều phối thành viên từ một nơi.", "Connect remote SSH hosts to launch and coordinate crew members from one place.";
        no_nodes: "Chưa có máy SSH nào.", "No SSH nodes configured.";
        connect_btn: "Kết nối", "Connect";
        connected_msg: "Đã kết nối tới {m}.", "Connected to {m}.";
        ssh_args_label: "Địa chỉ / tham số SSH", "SSH target / args";
        ssh_args_hint: "vd. user@192.168.1.10 hoặc --name vps-1 user@host", "e.g. user@192.168.1.10 or --name vps-1 user@host";
        add_node_btn: "Thêm máy", "Add node";
        added_node_msg: "Đã thêm máy SSH: {name}.", "Added SSH node: {name}.";
        err_node_fields: "Nhập địa chỉ hoặc tham số SSH.", "Enter an SSH target or arguments.";
        err_prefix: "Lỗi: {e}", "Error: {e}";
    }
}

/// Action emitted back to `PunibotApp` when the user delegates a squad/arena
/// command into the active chat thread.
#[derive(Default)]
pub struct CrewPageOutcome {
    pub send_to_chat: Option<String>,
}

struct FullSnapshot {
    enabled: bool,
    runtime: RuntimeInfo,
    clis: Vec<CliPresence>,
    aizen_checked: bool,
    status: CrewStatus,
    members: Result<Vec<CrewMember>, String>,
    nodes: Result<Vec<RemoteNode>, String>,
}

enum ActionResult {
    RuntimeInstalled(Result<RuntimeInfo, String>),
    AizenInstalled(Result<PathBuf, String>),
    EnabledToggled(bool, Result<(), String>),
    BlueprintLaunched(Blueprint, Result<String, String>),
    Launched(Result<String, String>),
    Stopped(bool, Result<String, String>),
    Resumed(Result<String, String>),
    Sent(String, bool, Result<String, String>),
    AddedNode(String, Result<String, String>),
    ConnectedNode(String, Result<String, String>),
}

enum PendingAction {
    ToggleEnabled(bool),
    InstallRuntime,
    InstallAizen,
    LaunchBlueprint(Blueprint),
    Launch,
    SelectScreen(String),
    StopMember(String),
    StopAll,
    ResumeMember(String),
    SendMessage,
    TypeEnter,
    AddNode,
    ConnectNode(Vec<String>, String),
}

pub struct CrewPage {
    enabled: bool,
    runtime: Option<RuntimeInfo>,
    clis: Vec<CliPresence>,
    aizen_reg_checked: bool,
    status: Option<CrewStatus>,
    members: Vec<CrewMember>,
    members_error: Option<String>,
    nodes: Vec<RemoteNode>,
    nodes_error: Option<String>,
    local_only: bool,

    refresh_busy: bool,
    refresh_slot: Arc<Mutex<Option<FullSnapshot>>>,
    loaded_at: Option<Instant>,
    needs_refresh: bool,

    action_busy: bool,
    installing_runtime: bool,
    installing_aizen: bool,
    toggling_enabled: bool,
    launching_blueprint: Option<Blueprint>,
    launching: bool,
    sending: bool,
    action_slot: Arc<Mutex<Option<ActionResult>>>,

    // Shared 1-click Squad & Arena task
    squad_task: String,

    // Single member launch form
    cli_index: usize,
    launch_name: String,
    launch_workdir: String,
    workdir_prefilled: bool,
    launch_worktree: String,
    launch_node: String,

    // Live terminal screen
    selected_member: Option<String>,
    screen_text: String,
    screen_error: Option<String>,
    screen_busy: bool,
    screen_slot: Arc<Mutex<Option<(String, Result<String, String>)>>>,
    screen_loaded_at: Option<Instant>,
    screen_force: bool,
    input_text: String,
    copied_at: Option<Instant>,

    // SSH nodes form
    node_ssh: String,

    // Feedback banner: (message, is_error)
    msg: Option<(String, bool)>,
    last_frame: u64,
}

impl Default for CrewPage {
    fn default() -> Self {
        let default_cli = crew::CREW_CLIS
            .iter()
            .position(|(id, _)| *id == "aizen")
            .unwrap_or(0);
        Self {
            enabled: false,
            runtime: None,
            clis: Vec::new(),
            aizen_reg_checked: false,
            status: None,
            members: Vec::new(),
            members_error: None,
            nodes: Vec::new(),
            nodes_error: None,
            local_only: true,
            refresh_busy: false,
            refresh_slot: Arc::new(Mutex::new(None)),
            loaded_at: None,
            needs_refresh: true,
            action_busy: false,
            installing_runtime: false,
            installing_aizen: false,
            toggling_enabled: false,
            launching_blueprint: None,
            launching: false,
            sending: false,
            action_slot: Arc::new(Mutex::new(None)),
            squad_task: String::new(),
            cli_index: default_cli,
            launch_name: String::new(),
            launch_workdir: String::new(),
            workdir_prefilled: false,
            launch_worktree: String::new(),
            launch_node: String::new(),
            selected_member: None,
            screen_text: String::new(),
            screen_error: None,
            screen_busy: false,
            screen_slot: Arc::new(Mutex::new(None)),
            screen_loaded_at: None,
            screen_force: false,
            input_text: String::new(),
            copied_at: None,
            node_ssh: String::new(),
            msg: None,
            last_frame: 0,
        }
    }
}

impl CrewPage {
    /// Selects a member (e.g. from the chat composer's `crew_dock`) and
    /// immediately fetches its live terminal screen on the next frame.
    pub fn select_member(&mut self, reference: String) {
        self.selected_member = Some(reference);
        self.screen_text.clear();
        self.screen_error = None;
        self.screen_loaded_at = None;
        self.screen_force = true;
        self.needs_refresh = true;
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        lang: &Lang,
        rt: &Runtime,
        state: &Arc<AppState>,
        default_workdir: &str,
    ) -> CrewPageOutcome {
        let t = CrewTr::get(lang);
        let p = *style::palette(ui);

        if !self.workdir_prefilled && !default_workdir.trim().is_empty() {
            if self.launch_workdir.trim().is_empty() {
                self.launch_workdir = default_workdir.trim().to_string();
            }
            self.workdir_prefilled = true;
        }

        let frame = ui.ctx().cumulative_frame_nr();
        if self.last_frame == 0 || frame > self.last_frame + 1 {
            self.needs_refresh = true;
            if self.selected_member.is_some() {
                self.screen_force = true;
            }
        }
        self.last_frame = frame;

        self.poll_results(t);

        let auto_refresh_due = self
            .loaded_at
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(8));
        if (self.needs_refresh || auto_refresh_due) && !self.refresh_busy {
            self.spawn_refresh(rt, state, ui.ctx());
        }

        let selected_running = self.selected_is_running();
        if let Some(target) = self.selected_member.clone() {
            let screen_due = self.screen_force
                || (selected_running
                    && self
                        .screen_loaded_at
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(2)));
            if screen_due && !self.screen_busy {
                self.spawn_read_screen(rt, state, ui.ctx(), target);
            }
        }

        if self.refresh_busy || self.action_busy || self.screen_busy {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if selected_running {
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        } else if self.is_installed() {
            ui.ctx().request_repaint_after(Duration::from_secs(8));
        }

        if let Some(at) = self.copied_at {
            if at.elapsed() >= Duration::from_secs(2) {
                self.copied_at = None;
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(250));
            }
        }

        let mut pending: Vec<PendingAction> = Vec::new();
        let mut do_refresh = false;
        let mut outcome = CrewPageOutcome::default();

        style::scroll_gutter(ui);
        let viewport_w = ui.available_width();
        let width = (viewport_w - 32.0).clamp(320.0, 920.0);
        let pad = ((viewport_w - width) * 0.5).max(8.0);
        egui::ScrollArea::vertical()
            .id_salt("crew-page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(pad);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        ui.set_max_width(width);
                        ui.add_space(6.0);

                        style::page_header(ui, Icon::DELEGATION, t.title, Some(t.subtitle), |ui| {
                            if self.refresh_busy {
                                style::spinner(ui, 15.0);
                                ui.add_space(4.0);
                            }
                            ui.add_enabled_ui(!self.refresh_busy, |ui| {
                                if style::secondary_button(ui, Some(Icon::REFRESH), t.refresh)
                                    .clicked()
                                {
                                    do_refresh = true;
                                }
                            });
                        });

                        if let Some((text, is_err)) = self.msg.clone() {
                            self.banner(ui, t, &p, &text, is_err);
                            ui.add_space(10.0);
                        }

                        self.status_section(ui, t, &p, &mut pending);
                        self.squads_section(
                            ui,
                            t,
                            &p,
                            default_workdir,
                            &mut pending,
                            &mut outcome.send_to_chat,
                        );
                        self.launch_section(ui, t, &p, &mut pending);
                        self.members_section(ui, t, &p, &mut pending, &mut do_refresh);
                        self.nodes_section(ui, t, &p, &mut pending);
                        ui.add_space(16.0);
                    });
                });
            });

        if do_refresh && !self.refresh_busy {
            self.spawn_refresh(rt, state, ui.ctx());
        }
        for action in pending {
            self.apply_action(action, t, rt, state, default_workdir, ui.ctx());
        }

        outcome
    }

    fn is_installed(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.installed)
            || self.runtime.as_ref().is_some_and(|r| r.binary.is_some())
    }

    fn aizen_installed(&self) -> bool {
        self.clis.iter().any(|c| c.id == "aizen" && c.installed)
    }

    fn effective_workdir(&self, default_workdir: &str) -> String {
        non_empty(&self.launch_workdir)
            .or_else(|| non_empty(default_workdir))
            .unwrap_or_else(|| ".".to_string())
    }

    fn selected_is_running(&self) -> bool {
        let Some(sel) = self.selected_member.as_deref() else {
            return false;
        };
        self.members
            .iter()
            .any(|m| member_target(m) == sel && m.running)
    }

    fn set_info(&mut self, text: impl Into<String>) {
        self.msg = Some((text.into(), false));
    }

    fn set_error(&mut self, text: impl Into<String>) {
        self.msg = Some((text.into(), true));
    }

    fn banner(&mut self, ui: &mut egui::Ui, t: &CrewTr, p: &Palette, text: &str, is_err: bool) {
        let (bg, fg, icon) = if is_err {
            (p.danger_bg, p.danger, Icon::ALERT)
        } else {
            (p.secondary, p.fg, Icon::CHECK)
        };
        egui::Frame::new()
            .fill(bg)
            .stroke(Stroke::new(
                1.0,
                if is_err {
                    p.danger.gamma_multiply(0.35)
                } else {
                    p.border
                },
            ))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // The button first: a text that wraps takes all the room there is.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    if style::icon_button(ui, Icon::X, t.close).clicked() {
                        self.msg = None;
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                        icons::show(ui, icon, 15.0, if is_err { p.danger } else { p.ok });
                        ui.add(
                            egui::Label::new(RichText::new(text).size(12.5).color(fg))
                                .wrap()
                                .selectable(true),
                        );
                    });
                });
            });
    }

    // ------------------------------------------------------------ polling

    fn poll_results(&mut self, t: &CrewTr) {
        let refresh = self.refresh_slot.lock().unwrap().take();
        if let Some(snap) = refresh {
            self.refresh_busy = false;
            self.loaded_at = Some(Instant::now());
            self.enabled = snap.enabled;
            self.runtime = Some(snap.runtime);
            self.clis = snap.clis;
            if snap.aizen_checked {
                self.aizen_reg_checked = true;
            }
            self.status = Some(snap.status);
            match snap.members {
                Ok(list) => {
                    self.members = list;
                    self.members_error = None;
                }
                Err(e) => {
                    self.members_error = Some(e);
                }
            }
            match snap.nodes {
                Ok(list) => {
                    self.nodes = list;
                    self.nodes_error = None;
                }
                Err(e) => {
                    self.nodes_error = Some(e);
                }
            }
        }

        let screen = self.screen_slot.lock().unwrap().take();
        if let Some((target, res)) = screen {
            self.screen_busy = false;
            self.screen_loaded_at = Some(Instant::now());
            if self.selected_member.as_deref() == Some(target.as_str()) {
                match res {
                    Ok(text) => {
                        self.screen_text = text;
                        self.screen_error = None;
                    }
                    Err(e) => {
                        self.screen_error = Some(e);
                    }
                }
            }
        }

        let action = self.action_slot.lock().unwrap().take();
        if let Some(res) = action {
            self.action_busy = false;
            self.installing_runtime = false;
            self.installing_aizen = false;
            self.toggling_enabled = false;
            self.launching_blueprint = None;
            self.launching = false;
            self.sending = false;
            match res {
                ActionResult::RuntimeInstalled(Ok(info)) => {
                    let ver = crew::short_version(
                        info.version.as_deref().unwrap_or(crew::ENGINE_VERSION),
                    );
                    self.runtime = Some(info);
                    self.set_info(t.installed_runtime_msg.replace("{v}", &ver));
                    self.needs_refresh = true;
                }
                ActionResult::RuntimeInstalled(Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::AizenInstalled(Ok(path)) => {
                    self.aizen_reg_checked = false;
                    self.set_info(
                        t.installed_aizen_msg
                            .replace("{p}", &path.display().to_string()),
                    );
                    self.needs_refresh = true;
                }
                ActionResult::AizenInstalled(Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::EnabledToggled(on, Ok(())) => {
                    self.enabled = on;
                    self.set_info(if on { t.enabled_msg } else { t.disabled_msg });
                    self.needs_refresh = true;
                }
                ActionResult::EnabledToggled(_, Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                    self.needs_refresh = true;
                }
                ActionResult::BlueprintLaunched(bp, Ok(out)) => {
                    let bp_title = blueprint_title(t, bp);
                    let detail = if out.trim().is_empty() {
                        bp_title.to_string()
                    } else {
                        format!("{bp_title} — {}", out.trim())
                    };
                    self.set_info(t.squad_launched_msg.replace("{m}", &detail));
                    self.needs_refresh = true;
                }
                ActionResult::BlueprintLaunched(bp, Err(e)) => {
                    let bp_title = blueprint_title(t, bp);
                    self.set_error(t.err_prefix.replace("{e}", &format!("{bp_title}: {e}")));
                }
                ActionResult::Launched(Ok(out)) => {
                    let detail = if out.trim().is_empty() { "OK" } else { out.trim() };
                    self.set_info(t.launched_msg.replace("{m}", detail));
                    self.launch_name.clear();
                    self.launch_worktree.clear();
                    self.needs_refresh = true;
                }
                ActionResult::Launched(Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::Stopped(all, Ok(out)) => {
                    if all {
                        self.set_info(t.stopped_all_msg);
                    } else {
                        let detail = if out.trim().is_empty() { "OK" } else { out.trim() };
                        self.set_info(t.stopped_msg.replace("{m}", detail));
                    }
                    self.needs_refresh = true;
                }
                ActionResult::Stopped(_, Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::Resumed(Ok(out)) => {
                    let detail = if out.trim().is_empty() { "OK" } else { out.trim() };
                    self.set_info(t.resumed_msg.replace("{m}", detail));
                    self.needs_refresh = true;
                }
                ActionResult::Resumed(Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::Sent(target, typed, Ok(_)) => {
                    self.input_text.clear();
                    let tmpl = if typed { t.typed_msg } else { t.sent_msg };
                    self.set_info(tmpl.replace("{target}", &target));
                    self.screen_force = true;
                }
                ActionResult::Sent(_, _, Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::AddedNode(name, Ok(_)) => {
                    self.node_ssh.clear();
                    self.set_info(t.added_node_msg.replace("{name}", &name));
                    self.needs_refresh = true;
                }
                ActionResult::AddedNode(_, Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
                ActionResult::ConnectedNode(name, Ok(_)) => {
                    self.set_info(t.connected_msg.replace("{m}", &name));
                    self.needs_refresh = true;
                }
                ActionResult::ConnectedNode(_, Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                }
            }
        }
    }

    fn spawn_refresh(&mut self, rt: &Runtime, state: &Arc<AppState>, ctx: &egui::Context) {
        self.needs_refresh = false;
        self.refresh_busy = true;
        let st = state.clone();
        let out = self.refresh_slot.clone();
        let ctx = ctx.clone();
        let local_only = self.local_only;
        let check_aizen = !self.aizen_reg_checked;
        rt.spawn(async move {
            crew::note_use();
            let cfg = st.config.read().await.clone();
            let enabled = Settings::from_config(&cfg).enabled;
            let runtime = crew::runtime(&cfg).await;
            let clis = crew::detect_clis();
            let mut aizen_checked = false;
            if check_aizen && clis.iter().any(|c| c.id == "aizen" && c.installed) {
                let _ = crew::ensure_aizen_registered(&cfg);
                aizen_checked = true;
            }
            let status = crew::status(&cfg).await;
            let (members, nodes) = if status.installed {
                let m = crew::list_members(&cfg, local_only).await;
                let n = crew::list_nodes(&cfg).await;
                (m, n)
            } else {
                (Ok(Vec::new()), Ok(Vec::new()))
            };
            *out.lock().unwrap() = Some(FullSnapshot {
                enabled,
                runtime,
                clis,
                aizen_checked,
                status,
                members,
                nodes,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_read_screen(
        &mut self,
        rt: &Runtime,
        state: &Arc<AppState>,
        ctx: &egui::Context,
        target: String,
    ) {
        self.screen_force = false;
        self.screen_busy = true;
        let st = state.clone();
        let out = self.screen_slot.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let cfg = st.config.read().await.clone();
            let res = crew::read_screen(&cfg, &target, 80).await;
            *out.lock().unwrap() = Some((target, res));
            ctx.request_repaint();
        });
    }

    fn apply_action(
        &mut self,
        action: PendingAction,
        t: &CrewTr,
        rt: &Runtime,
        state: &Arc<AppState>,
        default_workdir: &str,
        ctx: &egui::Context,
    ) {
        match action {
            PendingAction::SelectScreen(target) => {
                self.select_member(target);
            }
            PendingAction::ToggleEnabled(on) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                self.toggling_enabled = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let res = {
                        let mut c = st.config.write().await;
                        let mut s = Settings::from_config(&c);
                        s.enabled = on;
                        s.write(&mut c);
                        save_config(&c).map(|_| ()).map_err(|e| e.to_string())
                    };
                    *out.lock().unwrap() = Some(ActionResult::EnabledToggled(on, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::InstallRuntime => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                self.installing_runtime = true;
                self.msg = None;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let res = crew::install_runtime(&st.http).await;
                    *out.lock().unwrap() = Some(ActionResult::RuntimeInstalled(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::InstallAizen => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                self.installing_aizen = true;
                self.msg = None;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let res = crew::install_aizen(&st.http).await;
                    if res.is_ok() {
                        let cfg = st.config.read().await.clone();
                        let _ = crew::ensure_aizen_registered(&cfg);
                    }
                    *out.lock().unwrap() = Some(ActionResult::AizenInstalled(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::LaunchBlueprint(bp) => {
                if self.action_busy {
                    return;
                }
                let task = self.squad_task.trim().to_string();
                if task.is_empty() {
                    self.set_error(t.squad_need_task);
                    return;
                }
                let workdir = PathBuf::from(self.effective_workdir(default_workdir));
                self.action_busy = true;
                self.launching_blueprint = Some(bp);
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::launch_blueprint(&cfg, bp, &workdir, &task).await;
                    *out.lock().unwrap() = Some(ActionResult::BlueprintLaunched(bp, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::Launch => {
                if self.action_busy {
                    return;
                }
                let Some((cli, _)) = crew::CREW_CLIS.get(self.cli_index) else {
                    return;
                };
                let cli = (*cli).to_string();
                let name = non_empty(&self.launch_name);
                let workdir = non_empty(&self.launch_workdir).map(PathBuf::from);
                let worktree = non_empty(&self.launch_worktree);
                let node = non_empty(&self.launch_node);
                self.action_busy = true;
                self.launching = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::start_member(
                        &cfg,
                        &cli,
                        name.as_deref(),
                        workdir.as_deref(),
                        worktree.as_deref(),
                        node.as_deref(),
                        &[],
                    )
                    .await;
                    *out.lock().unwrap() = Some(ActionResult::Launched(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::StopMember(target) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::stop_member(&cfg, &target, false).await;
                    *out.lock().unwrap() = Some(ActionResult::Stopped(false, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::StopAll => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::stop_member(&cfg, "", true).await;
                    *out.lock().unwrap() = Some(ActionResult::Stopped(true, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::ResumeMember(target) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::resume_member(&cfg, &target).await;
                    *out.lock().unwrap() = Some(ActionResult::Resumed(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::SendMessage | PendingAction::TypeEnter => {
                if self.action_busy {
                    return;
                }
                let Some(target) = self.selected_member.clone() else {
                    return;
                };
                let text = self.input_text.clone();
                if text.trim().is_empty() {
                    return;
                }
                let typed = matches!(action, PendingAction::TypeEnter);
                self.action_busy = true;
                self.sending = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = if typed {
                        crew::type_text(&cfg, &target, &text, true).await
                    } else {
                        crew::send_message(&cfg, &target, &text).await
                    };
                    *out.lock().unwrap() = Some(ActionResult::Sent(target, typed, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::AddNode => {
                let ssh_args = split_args(&self.node_ssh);
                if ssh_args.is_empty() {
                    self.set_error(t.err_node_fields);
                    return;
                }
                if self.action_busy {
                    return;
                }
                let label = ssh_args.join(" ");
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::add_node(&cfg, &ssh_args).await;
                    *out.lock().unwrap() = Some(ActionResult::AddedNode(label, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::ConnectNode(args, label) => {
                if self.action_busy || args.is_empty() {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = crew::connect_node(&cfg, &args).await;
                    *out.lock().unwrap() = Some(ActionResult::ConnectedNode(label, res));
                    ctx.request_repaint();
                });
            }
        }
    }

    // ------------------------------------------------------------ sections

    fn status_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &CrewTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
    ) {
        let status = self.status.clone();
        let installed = self.is_installed();
        let engine_on = status.as_ref().is_some_and(|s| s.engine_running);
        let aizen_ok = self.aizen_installed();
        let loaded = status.is_some();

        style::section(
            ui,
            t.sec_status,
            None,
            Some(t.sec_status_help),
            |ui| {
                if loaded {
                    if engine_on {
                        style::badge(ui, t.badge_engine_on, p.ok, p.ok.gamma_multiply(0.14));
                    } else {
                        style::badge(ui, t.badge_engine_idle, p.muted_fg, p.secondary);
                    }
                }
            },
            |ui| {
                if let Some(st) = &status {
                    let raw_version = if !st.version.trim().is_empty() {
                        st.version.trim()
                    } else {
                        self.runtime
                            .as_ref()
                            .and_then(|r| r.version.as_deref())
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .unwrap_or(crew::ENGINE_VERSION)
                    };
                    let version_short = crew::short_version(raw_version);

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        if installed {
                            style::badge(ui, t.badge_ready, p.ok, p.ok.gamma_multiply(0.14));
                            style::badge(ui, &version_short, p.link, p.accent_soft)
                                .on_hover_text(format!("{}: {version_short}", t.version_label));
                            style::badge(
                                ui,
                                &format!("{}: {}", t.members_count_label, st.member_count),
                                p.fg,
                                p.secondary,
                            );
                        } else {
                            style::badge(ui, t.badge_missing, p.warn, p.warn.gamma_multiply(0.14));
                        }
                    });

                    let binary_path = st
                        .binary_path
                        .as_ref()
                        .or_else(|| self.runtime.as_ref().and_then(|r| r.binary.as_ref()));
                    let show_raw_version = installed && raw_version != version_short;
                    let has_tech =
                        binary_path.is_some() || !st.home.trim().is_empty() || show_raw_version;
                    if has_tech {
                        ui.add_space(4.0);
                        style::collapsing(
                            RichText::new(t.tech_details).size(12.0).color(p.muted_fg),
                        )
                        .id_salt("crew-tech-details")
                        .default_open(false)
                        .show(ui, |ui| {
                            if show_raw_version {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("{}:", t.version_label))
                                            .size(11.5)
                                            .color(p.muted_fg),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(raw_version)
                                                .monospace()
                                                .size(11.5)
                                                .color(p.muted_fg),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                });
                            }
                            if let Some(path) = binary_path {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("{}:", t.source_label))
                                            .size(11.5)
                                            .color(p.muted_fg),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(path.display().to_string())
                                                .monospace()
                                                .size(11.5)
                                                .color(p.body),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                });
                            }
                            if !st.home.trim().is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("{}:", t.home_label))
                                            .size(11.5)
                                            .color(p.muted_fg),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(st.home.trim())
                                                .monospace()
                                                .size(11.5)
                                                .color(p.muted_fg),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                });
                            }
                        });
                    }
                } else {
                    ui.horizontal(|ui| {
                        style::spinner(ui, 14.0);
                        ui.label(RichText::new(t.refreshing).size(12.5).color(p.muted_fg));
                    });
                }

                if loaded && !installed {
                    if let Some(found) = status.as_ref().and_then(|s| s.refused.as_ref()) {
                        let why = crew::refused_text(
                            &found.display().to_string(),
                            punibot_core::island::ui_vi(),
                        );
                        ui.add_space(6.0);
                        ui.label(RichText::new(why).size(12.5).color(p.warn));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if self.installing_runtime {
                            style::spinner(ui, 15.0);
                            ui.label(
                                RichText::new(t.installing_runtime)
                                    .size(12.5)
                                    .color(p.muted_fg),
                            );
                        } else {
                            ui.add_enabled_ui(!self.action_busy, |ui| {
                                if style::primary_button(
                                    ui,
                                    Some(Icon::DOWNLOAD),
                                    t.install_runtime_btn,
                                )
                                .clicked()
                                {
                                    pending.push(PendingAction::InstallRuntime);
                                }
                            });
                        }
                    });
                }

                style::row_rule(ui);

                let mut on = self.enabled;
                ui.add_enabled_ui(!self.action_busy, |ui| {
                    if style::toggle_row(ui, &mut on, t.enable_toggle).changed() {
                        pending.push(PendingAction::ToggleEnabled(on));
                    }
                });
                if self.toggling_enabled {
                    ui.horizontal(|ui| {
                        style::spinner(ui, 13.0);
                        ui.label(RichText::new(t.saving_toggle).size(12.0).color(p.muted_fg));
                    });
                }

                style::row_rule(ui);

                ui.horizontal(|ui| {
                    ui.label(style::strong(t.radar_label, 13.0).color(p.fg));
                    let installed_count = self.clis.iter().filter(|c| c.installed).count();
                    if !self.clis.is_empty() {
                        style::count_badge(ui, installed_count);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.installing_aizen {
                            ui.label(
                                RichText::new(t.installing_aizen)
                                    .size(12.0)
                                    .color(p.muted_fg),
                            );
                            style::spinner(ui, 13.0);
                        } else if !self.clis.is_empty() && !aizen_ok {
                            ui.add_enabled_ui(!self.action_busy, |ui| {
                                if style::row_action(ui, Icon::DOWNLOAD, t.install_aizen_btn, false)
                                    .clicked()
                                {
                                    pending.push(PendingAction::InstallAizen);
                                }
                            });
                        }
                    });
                });
                ui.add_space(4.0);

                if self.clis.is_empty() {
                    ui.horizontal(|ui| {
                        style::spinner(ui, 13.0);
                        ui.label(RichText::new(t.radar_scanning).size(12.0).color(p.muted_fg));
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        for cli in &self.clis {
                            let is_aizen = cli.id == "aizen";
                            let label = if cli.label.trim().is_empty() {
                                cli.id.as_str()
                            } else {
                                cli.label.as_str()
                            };
                            let tip = if cli.installed {
                                let path_str = cli
                                    .path
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| cli.id.clone());
                                if is_aizen {
                                    format!(
                                        "{} · {}",
                                        t.aizen_featured,
                                        t.radar_installed_tip.replace("{p}", &path_str)
                                    )
                                } else {
                                    t.radar_installed_tip.replace("{p}", &path_str)
                                }
                            } else if is_aizen {
                                format!("{} · {}", t.aizen_featured, t.radar_missing_tip)
                            } else {
                                t.radar_missing_tip.to_string()
                            };
                            radar_pill(ui, label, cli.installed, is_aizen, p).on_hover_text(tip);
                        }
                    });
                }
            },
        );
    }

    fn squads_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &CrewTr,
        p: &Palette,
        default_workdir: &str,
        pending: &mut Vec<PendingAction>,
        send_to_chat: &mut Option<String>,
    ) {
        let installed = self.is_installed();
        let effective_wd = self.effective_workdir(default_workdir);
        let task_trimmed = self.squad_task.trim().to_string();
        let task_ready = !task_trimmed.is_empty();
        let task_singleline = collapse_whitespace(&task_trimmed);

        style::section(
            ui,
            t.sec_squads,
            None,
            Some(t.sec_squads_help),
            |_| {},
            |ui| {
                ui.label(RichText::new(t.squad_task_label).size(12.5).color(p.muted_fg));
                ui.add_space(2.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.squad_task)
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .hint_text(t.squad_task_hint),
                );
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} {}",
                            t.squad_workdir_note,
                            truncate_middle(&effective_wd, 64)
                        ))
                        .monospace()
                        .size(11.5)
                        .color(p.muted_fg),
                    )
                    .on_hover_text(&effective_wd);
                });
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(t.squad_modes_hint)
                            .size(12.0)
                            .color(p.muted_fg),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);

                let avail = ui.available_width();
                let stacked = avail < 740.0;
                let gap = 12.0;

                let build_picks = crew::recommend_for_blueprint(Blueprint::BuildReview, &self.clis);
                let parallel_picks =
                    crew::recommend_for_blueprint(Blueprint::ParallelWorktree, &self.clis);
                let arena_picks = crew::recommend_for_blueprint(Blueprint::Arena, &self.clis);

                let specs = [
                    (
                        Blueprint::BuildReview,
                        Icon::SHIELD_CHECK,
                        t.bp_build_review_title,
                        t.bp_build_review_desc,
                        build_picks,
                        true,
                        format!("/crew squad build-review {task_singleline}"),
                        t.squad_delegate_ai,
                    ),
                    (
                        Blueprint::ParallelWorktree,
                        Icon::GIT_BRANCH,
                        t.bp_parallel_title,
                        t.bp_parallel_desc,
                        parallel_picks,
                        true,
                        format!("/crew squad parallel {task_singleline}"),
                        t.squad_delegate_ai,
                    ),
                    (
                        Blueprint::Arena,
                        Icon::SPARKLES,
                        t.bp_arena_title,
                        t.bp_arena_desc,
                        arena_picks,
                        false,
                        format!("/crew arena {task_singleline}"),
                        t.squad_arena_ai,
                    ),
                ];

                let format_cli_chip = |role: &str, cli: &str| -> String {
                    if cli.is_empty() || role == cli {
                        role.to_string()
                    } else if role.strip_prefix("arena-") == Some(cli) {
                        cli.to_string()
                    } else if role == "worker-a" {
                        format!("A: {cli}")
                    } else if role == "worker-b" {
                        format!("B: {cli}")
                    } else if role == "builder" {
                        format!("Code: {cli}")
                    } else if role == "reviewer" {
                        format!("Review: {cli}")
                    } else {
                        format!("{role}: {cli}")
                    }
                };

                let card_w = if stacked {
                    0.0
                } else {
                    ((avail - gap * 2.0) / 3.0).floor().max(220.0)
                };
                // 14px inner margin + 1px stroke on each side = 30px total chrome.
                let fixed_inner_w = (card_w - 30.0).max(160.0);
                let (card_h, inner_h, card_btns_h) = if stacked {
                    (0.0, 0.0, vec![32.0; specs.len()])
                } else {
                    let est_btn_w = |text: &str, strong: bool| -> f32 {
                        let font = if strong {
                            egui::FontId::new(14.0, style::sb())
                        } else {
                            egui::FontId::proportional(14.0)
                        };
                        (ui.painter()
                            .layout_no_wrap(text.to_string(), font, p.fg)
                            .size()
                            .x
                            + 50.0)
                            .max(72.0)
                    };
                    let auto_lbl_w = ui
                        .painter()
                        .layout_no_wrap(
                            t.squad_auto_picks.to_string(),
                            egui::FontId::proportional(11.0),
                            p.muted_fg,
                        )
                        .size()
                        .x;
                    let launching_w = 19.0
                        + ui.painter()
                            .layout_no_wrap(
                                t.squad_launching.to_string(),
                                egui::FontId::proportional(11.5),
                                p.muted_fg,
                            )
                            .size()
                            .x;
                    let mut max_needed_h = 154.0_f32;
                    let mut btns_heights = Vec::with_capacity(specs.len());
                    for spec in &specs {
                        let (bp, _, title, desc, picks, has_direct_launch, _, ai_btn_label) = spec;
                        let title_h = egui::WidgetText::from(style::strong(*title, 13.5))
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Wrap),
                                (fixed_inner_w - 22.0).max(60.0),
                                egui::TextStyle::Body,
                            )
                            .size()
                            .y
                            .max(20.0);
                        let desc_h = egui::WidgetText::from(RichText::new(*desc).size(12.0))
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Wrap),
                                fixed_inner_w,
                                egui::TextStyle::Body,
                            )
                            .size()
                            .y;
                        let chips_h = if picks.is_empty() {
                            egui::WidgetText::from(
                                RichText::new(t.squad_no_cli_detected).size(11.0),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Wrap),
                                (fixed_inner_w - auto_lbl_w - 4.0).max(60.0),
                                egui::TextStyle::Body,
                            )
                            .size()
                            .y
                            .max(20.0)
                        } else {
                            let mut line_x = auto_lbl_w;
                            let mut rows = 1_usize;
                            for (role, cli) in picks {
                                let chip = format_cli_chip(role, cli);
                                let chip_w = ui
                                    .painter()
                                    .layout_no_wrap(
                                        chip,
                                        egui::FontId::proportional(11.5),
                                        p.link,
                                    )
                                    .size()
                                    .x
                                    + 16.0;
                                if line_x + 4.0 + chip_w > fixed_inner_w - 2.0 {
                                    rows += 1;
                                    line_x = chip_w;
                                } else {
                                    line_x += 4.0 + chip_w;
                                }
                            }
                            rows as f32 * 20.0 + (rows - 1) as f32 * 4.0
                        };
                        let btns_h = if *has_direct_launch {
                            let first_w = if self.launching_blueprint == Some(*bp) {
                                launching_w
                            } else {
                                est_btn_w(t.squad_launch_now, true)
                            };
                            let dual_w = first_w + 6.0 + est_btn_w(ai_btn_label, false);
                            if dual_w > fixed_inner_w - 2.0 {
                                70.0
                            } else {
                                32.0
                            }
                        } else {
                            32.0
                        };
                        btns_heights.push(btns_h);
                        let needed = title_h + 6.0 + desc_h + 8.0 + chips_h + 8.0 + btns_h;
                        max_needed_h = max_needed_h.max(needed.ceil());
                    }
                    (max_needed_h + 30.0, max_needed_h, btns_heights)
                };

                let render_card = |ui: &mut egui::Ui,
                                   spec: &(
                    Blueprint,
                    Icon,
                    &str,
                    &str,
                    Vec<(String, String)>,
                    bool,
                    String,
                    &str,
                ),
                                   fixed_h: Option<(f32, f32)>,
                                   pending: &mut Vec<PendingAction>,
                                   send_to_chat: &mut Option<String>| {
                    let (bp, icon, title, desc, picks, has_direct_launch, chat_cmd, ai_btn_label) =
                        spec;
                    let render_buttons = |ui: &mut egui::Ui,
                                          pending: &mut Vec<PendingAction>,
                                          send_to_chat: &mut Option<String>| {
                        if *has_direct_launch {
                            let is_this_busy = self.launching_blueprint == Some(*bp);
                            if is_this_busy {
                                style::spinner(ui, 13.0);
                                ui.label(
                                    RichText::new(t.squad_launching)
                                        .size(11.5)
                                        .color(p.muted_fg),
                                );
                            } else {
                                let can_direct = task_ready && installed && !self.action_busy;
                                let disabled_tip = if !installed {
                                    t.squad_need_runtime
                                } else {
                                    t.squad_need_task
                                };
                                let resp = ui
                                    .add_enabled_ui(can_direct, |ui| {
                                        style::primary_button(
                                            ui,
                                            Some(Icon::PLAY),
                                            t.squad_launch_now,
                                        )
                                    })
                                    .inner
                                    .on_disabled_hover_text(disabled_tip);
                                if resp.clicked() {
                                    pending.push(PendingAction::LaunchBlueprint(*bp));
                                }
                            }
                            let resp = ui
                                .add_enabled_ui(task_ready, |ui| {
                                    style::secondary_button(
                                        ui,
                                        Some(Icon::SPARKLE),
                                        ai_btn_label,
                                    )
                                })
                                .inner
                                .on_disabled_hover_text(t.squad_need_task);
                            if resp.clicked() {
                                *send_to_chat = Some(chat_cmd.clone());
                            }
                        } else {
                            let resp = ui
                                .add_enabled_ui(task_ready, |ui| {
                                    style::primary_button(
                                        ui,
                                        Some(Icon::SPARKLES),
                                        ai_btn_label,
                                    )
                                })
                                .inner
                                .on_disabled_hover_text(t.squad_need_task);
                            if resp.clicked() {
                                *send_to_chat = Some(chat_cmd.clone());
                            }
                        }
                    };

                    egui::Frame::new()
                        .fill(p.secondary)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                let inner_w = if stacked {
                                    ui.available_width().max(160.0)
                                } else {
                                    fixed_inner_w
                                };
                                ui.set_width(inner_w);
                                ui.set_max_width(inner_w);
                                if let Some((h, _)) = fixed_h {
                                    ui.set_min_height(h);
                                    ui.set_max_height(h);
                                }
                                ui.scope(|ui| {
                                    ui.spacing_mut().interact_size.y = 20.0;
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                                        icons::show(ui, *icon, 16.0, p.accent);
                                        ui.add(
                                            egui::Label::new(
                                                style::strong(*title, 13.5).color(p.fg),
                                            )
                                            .wrap(),
                                        );
                                    });
                                });
                                ui.add_space(6.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(*desc).size(12.0).color(p.muted_fg),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(8.0);

                                // Auto-picked CLIs row
                                ui.scope(|ui| {
                                    ui.spacing_mut().interact_size.y = 20.0;
                                    ui.horizontal_wrapped(|ui| {
                                        ui.set_width(inner_w);
                                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(t.squad_auto_picks)
                                                    .size(11.0)
                                                    .color(p.muted_fg),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                        );
                                        if picks.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(t.squad_no_cli_detected)
                                                        .size(11.0)
                                                        .color(p.muted_fg),
                                                )
                                                .wrap(),
                                            );
                                        } else {
                                            for (role, cli) in picks {
                                                let chip = format_cli_chip(role, cli);
                                                style::badge(ui, &chip, p.link, p.accent_soft);
                                            }
                                        }
                                    });
                                });

                                if let Some((_, btns_h)) = fixed_h {
                                    ui.add_space(8.0);
                                    ui.with_layout(
                                        egui::Layout::bottom_up(egui::Align::Min),
                                        |ui| {
                                            ui.allocate_ui_with_layout(
                                                egui::vec2(inner_w, btns_h),
                                                egui::Layout::left_to_right(egui::Align::Center)
                                                    .with_main_wrap(true),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing =
                                                        egui::vec2(6.0, 6.0);
                                                    render_buttons(ui, pending, send_to_chat);
                                                },
                                            );
                                        },
                                    );
                                } else {
                                    ui.add_space(10.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                                        render_buttons(ui, pending, send_to_chat);
                                    });
                                }
                            });
                        });
                };

                if stacked {
                    for (idx, spec) in specs.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(gap);
                        }
                        render_card(ui, spec, None, pending, send_to_chat);
                    }
                } else {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for (spec, btns_h) in specs.iter().zip(card_btns_h.iter()) {
                            ui.allocate_ui_with_layout(
                                egui::vec2(card_w, card_h),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    render_card(
                                        ui,
                                        spec,
                                        Some((inner_h, *btns_h)),
                                        pending,
                                        send_to_chat,
                                    );
                                },
                            );
                        }
                    });
                }
            },
        );
    }

    fn launch_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &CrewTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
    ) {
        let installed = self.is_installed();
        let cli_status = |id: &str| -> Option<bool> {
            self.clis
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.installed)
        };

        style::section(
            ui,
            t.sec_launch,
            None,
            Some(t.sec_launch_help),
            |_| {},
            |ui| {
                ui.add_enabled_ui(installed && !self.launching, |ui| {
                    egui::Grid::new("crew-launch-grid")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new(t.cli_label).size(13.0).color(p.muted_fg));
                            let current_label = crew::CREW_CLIS
                                .get(self.cli_index)
                                .map(|(id, label)| {
                                    let base = if label.is_empty() {
                                        (*id).to_string()
                                    } else {
                                        format!("{label} ({id})")
                                    };
                                    match cli_status(id) {
                                        Some(true) => format!("● {base}"),
                                        Some(false) => format!("○ {base}"),
                                        None => base,
                                    }
                                })
                                .unwrap_or_default();
                            style::combo("crew-cli")
                                .width(style::fit(ui, 300.0))
                                .selected_text(current_label)
                                .show_ui(ui, |ui| {
                                    for (idx, (id, label)) in crew::CREW_CLIS.iter().enumerate() {
                                        let base = if label.is_empty() {
                                            (*id).to_string()
                                        } else {
                                            format!("{label} ({id})")
                                        };
                                        let text = match cli_status(id) {
                                            Some(true) => {
                                                format!("● {base} · {}", t.cli_installed_tag)
                                            }
                                            Some(false) => {
                                                format!("○ {base} · {}", t.cli_missing_tag)
                                            }
                                            None => base,
                                        };
                                        style::menu_value(ui, &mut self.cli_index, idx, text);
                                    }
                                });
                            ui.end_row();

                            ui.label(RichText::new(t.name_label).size(13.0).color(p.muted_fg));
                            ui.add(
                                style::line_edit(&mut self.launch_name)
                                    .hint_text(t.name_hint)
                                    .desired_width(style::fit(ui, 300.0)),
                            );
                            ui.end_row();

                            ui.label(RichText::new(t.workdir_label).size(13.0).color(p.muted_fg));
                            let wd_w = style::fit(ui, 480.0);
                            ui.add(
                                style::line_edit(&mut self.launch_workdir)
                                    .hint_text(t.workdir_hint)
                                    .desired_width(wd_w),
                            );
                            ui.end_row();

                            ui.label(RichText::new(t.worktree_label).size(13.0).color(p.muted_fg));
                            ui.add(
                                style::line_edit(&mut self.launch_worktree)
                                    .hint_text(t.worktree_hint)
                                    .desired_width(style::fit(ui, 300.0)),
                            );
                            ui.end_row();

                            ui.label(RichText::new(t.node_label).size(13.0).color(p.muted_fg));
                            ui.horizontal_wrapped(|ui| {
                                ui.add(
                                    style::line_edit(&mut self.launch_node)
                                        .hint_text(t.node_hint)
                                        .desired_width(style::fit(ui, 220.0)),
                                );
                                if !self.nodes.is_empty() {
                                    let sel = if self.launch_node.trim().is_empty() {
                                        t.node_local
                                    } else {
                                        self.launch_node.trim()
                                    };
                                    style::combo("crew-launch-node-pick")
                                        .width(140.0)
                                        .selected_text(sel)
                                        .show_ui(ui, |ui| {
                                            style::menu_value(
                                                ui,
                                                &mut self.launch_node,
                                                String::new(),
                                                t.node_local,
                                            );
                                            for n in &self.nodes {
                                                style::menu_value(
                                                    ui,
                                                    &mut self.launch_node,
                                                    n.name.clone(),
                                                    &n.name,
                                                );
                                            }
                                        });
                                }
                            });
                            ui.end_row();
                        });

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if self.launching {
                            style::spinner(ui, 14.0);
                            ui.label(RichText::new(t.launching).size(12.5).color(p.muted_fg));
                        } else if ui
                            .add_enabled_ui(!self.action_busy, |ui| {
                                style::primary_button(ui, Some(Icon::PLAY), t.launch_btn)
                            })
                            .inner
                            .clicked()
                        {
                            pending.push(PendingAction::Launch);
                        }
                    });
                });

                if self.status.is_some() && !installed {
                    ui.add_space(4.0);
                    ui.label(RichText::new(t.need_install_hint).size(12.0).color(p.muted_fg));
                }
            },
        );
    }

    fn members_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &CrewTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
        do_refresh: &mut bool,
    ) {
        let count = self.members.len();
        let can_stop_all = count > 0 && !self.action_busy;
        let local_only = self.local_only;
        let mut next_local = local_only;
        let mut stop_all = false;

        style::section(
            ui,
            t.sec_members,
            Some(count),
            Some(t.sec_members_help),
            |ui| {
                ui.add_enabled_ui(can_stop_all, |ui| {
                    if style::row_action(ui, Icon::STOP, t.stop_all, true).clicked() {
                        stop_all = true;
                    }
                });
                ui.add_space(8.0);
                let cur = if local_only { 0 } else { 1 };
                if let Some(i) =
                    style::segmented(ui, "crew-scope", &[t.filter_local, t.filter_all], cur)
                {
                    next_local = i == 0;
                }
            },
            |ui| {
                if let Some(err) = &self.members_error {
                    ui.horizontal(|ui| {
                        icons::show(ui, Icon::ALERT, 14.0, p.danger);
                        ui.add(
                            egui::Label::new(RichText::new(err).size(12.0).color(p.danger))
                                .wrap()
                                .selectable(true),
                        );
                    });
                    ui.add_space(6.0);
                }

                if self.members.is_empty() {
                    style::empty_state(ui, Icon::BOT, t.no_members);
                } else {
                    let sel = self.selected_member.clone();
                    let busy = self.action_busy;
                    for (idx, member) in self.members.iter().enumerate() {
                        if idx > 0 {
                            style::row_rule(ui);
                        }
                        let target = member_target(member).to_string();
                        let is_selected = sel.as_deref() == Some(target.as_str());
                        member_row(ui, t, p, member, is_selected, busy, &target, pending);
                    }
                }

                if let Some(target) = self.selected_member.clone() {
                    ui.add_space(12.0);
                    self.terminal_panel(ui, t, p, &target, pending);
                }
            },
        );

        if stop_all {
            pending.push(PendingAction::StopAll);
        }
        if next_local != self.local_only {
            self.local_only = next_local;
            *do_refresh = true;
        }
    }

    fn terminal_panel(
        &mut self,
        ui: &mut egui::Ui,
        t: &CrewTr,
        p: &Palette,
        target: &str,
        pending: &mut Vec<PendingAction>,
    ) {
        let member = self
            .members
            .iter()
            .find(|m| member_target(m) == target)
            .cloned();
        let running = member.as_ref().is_some_and(|m| m.running);
        let display_name = member
            .as_ref()
            .map(member_display_name)
            .unwrap_or_else(|| target.to_string());

        egui::Frame::new()
            .fill(p.secondary)
            .stroke(Stroke::new(1.0, p.border_strong))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    icons::show(ui, Icon::TERMINAL, 15.0, p.accent);
                    ui.label(
                        style::strong(format!("{} · {display_name}", t.screen_title), 13.5)
                            .color(p.fg),
                    );
                    style::dot(ui, if running { p.ok } else { p.muted_fg });
                    if running {
                        ui.label(RichText::new(t.screen_auto_tip).size(11.5).color(p.muted_fg));
                    }
                    if self.screen_busy {
                        style::spinner(ui, 13.0);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::icon_button(ui, Icon::X, t.close).clicked() {
                            self.selected_member = None;
                            self.screen_text.clear();
                            self.screen_error = None;
                        }
                        if style::icon_button(ui, Icon::REFRESH, t.refresh).clicked() {
                            self.screen_force = true;
                        }
                        let copied = self.copied_at.is_some();
                        if style::row_action(
                            ui,
                            if copied { Icon::CHECK } else { Icon::COPY },
                            if copied { t.copied } else { t.copy },
                            false,
                        )
                        .clicked()
                        {
                            ui.ctx().copy_text(self.screen_text.clone());
                            self.copied_at = Some(Instant::now());
                        }
                    });
                });

                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(p.bubble)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(8.0)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::both()
                            .id_salt(("crew-screen", target))
                            .max_height(320.0)
                            .auto_shrink([false, false])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if let Some(err) = &self.screen_error {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(err)
                                                .monospace()
                                                .size(12.0)
                                                .color(p.danger),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                } else if self.screen_text.is_empty() && self.screen_busy {
                                    ui.label(
                                        RichText::new(t.screen_loading)
                                            .size(12.0)
                                            .color(p.muted_fg),
                                    );
                                } else if self.screen_text.trim().is_empty() {
                                    ui.label(
                                        RichText::new(t.screen_empty)
                                            .monospace()
                                            .size(12.0)
                                            .color(p.muted_fg),
                                    );
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&self.screen_text)
                                                .monospace()
                                                .size(12.0)
                                                .color(p.fg),
                                        )
                                        .selectable(true),
                                    );
                                }
                            });
                    });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    let input_w = (ui.available_width() - 290.0).max(style::fit(ui, 200.0));
                    let resp = ui.add_enabled(
                        !self.sending,
                        style::line_edit(&mut self.input_text)
                            .hint_text(t.input_hint)
                            .desired_width(input_w),
                    );
                    let enter_send = resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
                    let ready = !self.input_text.trim().is_empty() && !self.action_busy;
                    if self.sending {
                        style::spinner(ui, 14.0);
                    }
                    ui.add_enabled_ui(ready, |ui| {
                        if style::primary_button(ui, Some(Icon::ARROW_RIGHT), t.send_msg_btn)
                            .clicked()
                            || (enter_send && ready)
                        {
                            pending.push(PendingAction::SendMessage);
                        }
                        if style::secondary_button(ui, Some(Icon::TERMINAL), t.type_enter_btn)
                            .clicked()
                        {
                            pending.push(PendingAction::TypeEnter);
                        }
                    });
                });
            });
    }

    fn nodes_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &CrewTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
    ) {
        let count = self.nodes.len();
        let header = format!("{} ({count})", t.sec_nodes);

        egui::Frame::new()
            .fill(p.card)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(style::corner_radius())
            .inner_margin(egui::Margin {
                left: 20,
                right: 20,
                top: 12,
                bottom: 12,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                style::collapsing(style::strong(&header, 14.5).color(p.fg))
                    .id_salt("crew-nodes-collapse")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(t.sec_nodes_help).size(12.5).color(p.muted_fg),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);

                        if let Some(err) = &self.nodes_error {
                            ui.horizontal(|ui| {
                                icons::show(ui, Icon::ALERT, 14.0, p.danger);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(err).size(12.0).color(p.danger),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                            });
                            ui.add_space(6.0);
                        }

                        if self.nodes.is_empty() {
                            style::empty_state(ui, Icon::GLOBE, t.no_nodes);
                        } else {
                            for (idx, n) in self.nodes.iter().enumerate() {
                                if idx > 0 {
                                    style::row_rule(ui);
                                }
                                let lower = n.state.to_ascii_lowercase();
                                let online = lower.contains("connected")
                                    || lower.contains("online")
                                    || lower.contains("running")
                                    || lower.contains("ok");
                                let dot_color = if online { p.ok } else { p.muted_fg };
                                let row_resp = ui.horizontal(|ui| {
                                    style::dot(ui, dot_color);
                                    ui.label(style::strong(&n.name, 13.5).color(p.fg));
                                    if !n.host.is_empty() {
                                        ui.label(
                                            RichText::new(&n.host)
                                                .monospace()
                                                .size(12.0)
                                                .color(p.muted_fg),
                                        );
                                    }
                                    if !n.state.is_empty() {
                                        style::badge(
                                            ui,
                                            &n.state,
                                            if online { p.ok } else { p.muted_fg },
                                            if online {
                                                p.ok.gamma_multiply(0.14)
                                            } else {
                                                p.secondary
                                            },
                                        );
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.add_enabled_ui(!self.action_busy, |ui| {
                                                if style::row_action(
                                                    ui,
                                                    Icon::PLUG,
                                                    t.connect_btn,
                                                    false,
                                                )
                                                .clicked()
                                                {
                                                    let arg = if !n.name.trim().is_empty() {
                                                        n.name.trim().to_string()
                                                    } else {
                                                        n.host.trim().to_string()
                                                    };
                                                    let label = arg.clone();
                                                    pending.push(PendingAction::ConnectNode(
                                                        vec![arg],
                                                        label,
                                                    ));
                                                }
                                            });
                                        },
                                    );
                                });
                                if !n.raw.trim().is_empty() {
                                    row_resp.response.on_hover_text(n.raw.trim());
                                }
                            }
                        }

                        style::row_rule(ui);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(t.ssh_args_label)
                                    .size(12.5)
                                    .color(p.muted_fg),
                            );
                            ui.add(
                                style::line_edit(&mut self.node_ssh)
                                    .hint_text(t.ssh_args_hint)
                                    .desired_width(style::fit(ui, 340.0)),
                            );
                            let ready = !self.node_ssh.trim().is_empty() && !self.action_busy;
                            // (The last of the row. In a ui of its own it would not
                            // wrap below the field.)
                            if !ready {
                                ui.disable();
                            }
                            if style::primary_button(ui, Some(Icon::PLUS), t.add_node_btn).clicked() {
                                pending.push(PendingAction::AddNode);
                            }
                        });
                    });
            });
    }
}

fn radar_pill(
    ui: &mut egui::Ui,
    label: &str,
    installed: bool,
    featured: bool,
    p: &Palette,
) -> egui::Response {
    let font = egui::FontId::proportional(12.0);
    let fg = if installed { p.fg } else { p.muted_fg };
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
    let size = egui::vec2(galley.size().x + 26.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let fill = if featured && installed {
        p.accent_soft
    } else if installed {
        p.card
    } else {
        p.secondary
    };
    let stroke_color = if featured {
        p.accent.gamma_multiply(if installed { 0.55 } else { 0.3 })
    } else if installed {
        p.border_strong
    } else {
        p.border
    };
    ui.painter()
        .rect(rect, 12.0, fill, Stroke::new(1.0, stroke_color), egui::StrokeKind::Inside);
    let dot_color = if installed {
        p.ok
    } else {
        p.muted_fg.gamma_multiply(0.5)
    };
    ui.painter()
        .circle_filled(egui::pos2(rect.left() + 10.0, rect.center().y), 3.0, dot_color);
    ui.painter().galley(
        egui::pos2(rect.left() + 18.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

#[allow(clippy::too_many_arguments)]
fn member_row(
    ui: &mut egui::Ui,
    t: &CrewTr,
    p: &Palette,
    member: &CrewMember,
    selected: bool,
    busy: bool,
    target: &str,
    pending: &mut Vec<PendingAction>,
) {
    let dot_color = if member.running { p.ok } else { p.muted_fg };
    let display = member_display_name(member);
    let state_text = if !member.state.trim().is_empty() {
        member.state.trim()
    } else if member.running {
        t.state_running
    } else {
        t.state_stopped
    };
    let bg = if selected {
        p.accent_soft
    } else {
        Color32::TRANSPARENT
    };
    let border = if selected {
        Stroke::new(1.0, p.accent.gamma_multiply(0.35))
    } else {
        Stroke::NONE
    };

    egui::Frame::new()
        .fill(bg)
        .stroke(border)
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                style::dot(ui, dot_color);
                ui.label(style::strong(&display, 13.5).color(p.fg));
                if !member.reference.is_empty() && member.reference != display {
                    ui.label(
                        RichText::new(&member.reference)
                            .monospace()
                            .size(11.5)
                            .color(p.muted_fg),
                    );
                }
                if !member.cli.is_empty() {
                    style::badge(ui, &member.cli, p.link, p.accent_soft);
                }
                if !member.machine.is_empty() {
                    style::badge(ui, &member.machine, p.muted_fg, p.secondary);
                }
                style::badge(
                    ui,
                    state_text,
                    if member.running { p.ok } else { p.muted_fg },
                    if member.running {
                        p.ok.gamma_multiply(0.14)
                    } else {
                        p.secondary
                    },
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(!busy, |ui| {
                        if member.running {
                            if style::row_action(ui, Icon::STOP, t.btn_stop, true).clicked() {
                                pending.push(PendingAction::StopMember(target.to_string()));
                            }
                        } else if style::row_action(ui, Icon::PLAY, t.btn_resume, false).clicked() {
                            pending.push(PendingAction::ResumeMember(target.to_string()));
                        }
                    });
                    if style::row_action(ui, Icon::TERMINAL, t.btn_screen, false).clicked() {
                        pending.push(PendingAction::SelectScreen(target.to_string()));
                    }
                });
            });

            if !member.workdir.is_empty() || !member.summary.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    if !member.workdir.is_empty() {
                        let shown = truncate_middle(&member.workdir, 56);
                        ui.add(
                            egui::Label::new(
                                RichText::new(shown)
                                    .monospace()
                                    .size(11.5)
                                    .color(p.muted_fg),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&member.workdir);
                    }
                    if !member.summary.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&member.summary).size(12.0).color(p.muted_fg),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&member.summary);
                    }
                });
            }
        });
}

fn blueprint_title<'a>(t: &'a CrewTr, bp: Blueprint) -> &'a str {
    match bp {
        Blueprint::BuildReview => t.bp_build_review_title,
        Blueprint::ParallelWorktree => t.bp_parallel_title,
        Blueprint::Arena => t.bp_arena_title,
    }
}

fn member_target(m: &CrewMember) -> &str {
    if !m.reference.is_empty() {
        &m.reference
    } else if !m.id.is_empty() {
        &m.id
    } else {
        &m.name
    }
}

fn member_display_name(m: &CrewMember) -> String {
    if !m.name.is_empty() {
        m.name.clone()
    } else if !m.reference.is_empty() {
        m.reference.clone()
    } else {
        m.id.clone()
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars || max_chars < 8 {
        return s.to_string();
    }
    let head = max_chars / 2 - 1;
    let tail = max_chars - head - 1;
    let prefix: String = s.chars().take(head).collect();
    let suffix: String = s.chars().skip(count - tail).collect();
    format!("{prefix}…{suffix}")
}

/// Splits an SSH argument string on whitespace while preserving single/double
/// quoted segments.
fn split_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}
