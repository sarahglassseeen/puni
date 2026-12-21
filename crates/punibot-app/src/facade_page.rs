//! The "Agent Team" (`Đội Agent`) page (main area, opened from the sidebar):
//! manages Facade Code sidecar binaries, MCP connection, quick agent launches,
//! live PTY terminal screen viewing/messaging, and SSH Agent Mesh machines.
//!
//! All `facade.exe` subprocess calls, config updates, MCP syncs, screen reads,
//! and binary downloads run asynchronously on `Runtime` via `rt.spawn` and
//! report results through shared `Arc<Mutex<...>>` slots — the UI thread never
//! blocks on `rt.block_on`.

use eframe::egui::{self, Color32, RichText, Stroke};
use punibot_core::config::save_config;
use punibot_core::facade::{self, FacadeAgent, FacadeMachine, FacadeStatus, Settings};
use punibot_core::mcp::ServerStatus;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Lang;
use crate::icons::{self, Icon};
use crate::style::{self, Palette};

crate::tr_table! {
    pub struct FacadeTr ("facade") {
        title: "Đội Agent", "Agent Team";
        subtitle: "Chạy song song nhiều CLI lập trình trong PTY, theo dõi màn hình trực tiếp và kết nối đa máy SSH qua Facade Code.", "Run multiple coding CLIs in parallel PTYs, inspect live terminal screens, and connect SSH machines via Facade Code.";
        refresh: "Làm mới", "Refresh";
        refreshing: "Đang tải…", "Loading…";
        close: "Đóng", "Close";
        copy: "Sao chép", "Copy";
        copied: "Đã sao chép", "Copied";

        sec_status: "Trạng thái & Kết nối", "Status & MCP";
        sec_status_help: "Quản lý binary Facade Framework, daemon cục bộ và kết nối MCP cung cấp 8 tool điều phối agent cho AI.", "Manage Facade Framework binaries, the local daemon, and the MCP connection providing 8 agent-orchestration tools to the AI.";
        version_label: "Phiên bản", "Version";
        source_label: "Đường dẫn binary", "Binary path";
        mcp_path_label: "Đường dẫn MCP", "MCP path";
        home_label: "Thư mục dữ liệu", "Data home";
        agents_count_label: "Số agent", "Agents";
        not_installed: "Chưa cài đặt", "Not installed";
        daemon_label: "Daemon", "Daemon";
        daemon_running: "Đang chạy", "Running";
        daemon_idle: "Nghỉ", "Idle";
        mcp_label: "MCP", "MCP";
        mcp_connected: "Đã kết nối", "Connected";
        mcp_connecting: "Đang kết nối…", "Connecting…";
        mcp_failed: "Lỗi kết nối", "Connection error";
        mcp_auth: "Cần đăng nhập", "Sign-in required";
        mcp_disconnected: "Chưa kết nối", "Not connected";
        mcp_tools_suffix: "({n} tool)", "({n} tools)";
        mcp_toggle: "Bật kết nối MCP Facade (8 tool cho AI)", "Enable Facade MCP connection (8 AI tools)";
        mcp_saving: "Đang áp dụng…", "Applying…";
        mcp_enabled_msg: "Đã bật kết nối MCP Facade và đồng bộ.", "Enabled Facade MCP and synced.";
        mcp_disabled_msg: "Đã tắt kết nối MCP Facade.", "Disabled Facade MCP.";
        install_btn: "Tải & cài Facade (v{v})", "Download & install Facade (v{v})";
        installing: "Đang tải và cài đặt Facade…", "Downloading and installing Facade…";
        installed_msg: "Đã cài Facade {v} thành công.", "Installed Facade {v}.";

        sec_launch: "Khởi chạy Agent mới", "Quick Launch";
        sec_launch_help: "Tạo một phiên CLI mới chạy độc lập trong PTY (có thể tách git worktree hoặc chạy trên máy SSH từ xa).", "Start a new CLI session running inside its own PTY (optionally on a git worktree or remote SSH machine).";
        cli_label: "CLI", "CLI";
        name_label: "Tên (tuỳ chọn)", "Name (optional)";
        name_hint: "vd. backend-api", "e.g. backend-api";
        workdir_label: "Thư mục làm việc", "Working directory";
        workdir_hint: "Để trống = mặc định", "Empty = default";
        worktree_label: "Nhánh worktree (tuỳ chọn)", "Git worktree (optional)";
        worktree_hint: "vd. feat/login", "e.g. feat/login";
        machine_label: "Máy SSH (tuỳ chọn)", "SSH machine (optional)";
        machine_hint: "vd. vps-1", "e.g. vps-1";
        launch_btn: "Khởi chạy", "Launch";
        launching: "Đang khởi chạy…", "Launching…";
        launched_msg: "Đã khởi chạy: {m}", "Launched: {m}";
        need_install_hint: "Cần cài đặt Facade trước khi khởi chạy agent.", "Install Facade before launching agents.";

        sec_agents: "Đội Agent & Màn hình trực tiếp", "Agent Panel & Live Terminal";
        sec_agents_help: "Xem trạng thái các agent đang chạy hoặc tạm nghỉ, mở màn hình PTY trực tiếp và gửi tin nhắn hoặc lệnh.", "Inspect running or stopped agents, open their live PTY terminal screen, and send messages or commands.";
        filter_local: "Chỉ máy này", "Local only";
        filter_all: "Tất cả máy", "All machines";
        stop_all: "Dừng tất cả", "Stop all";
        no_agents: "Chưa có agent nào.", "No agents yet.";
        state_running: "đang chạy", "running";
        state_stopped: "đã dừng", "stopped";
        btn_screen: "Màn hình", "Screen";
        btn_stop: "Dừng", "Stop";
        btn_resume: "Tiếp tục", "Resume";
        stopped_msg: "Đã dừng: {m}", "Stopped: {m}";
        stopped_all_msg: "Đã gửi lệnh dừng tất cả agent.", "Sent stop command for all agents.";
        resumed_msg: "Đã tiếp tục: {m}", "Resumed: {m}";
        screen_title: "Màn hình trực tiếp", "Live terminal";
        screen_loading: "Đang đọc màn hình…", "Reading screen…";
        screen_empty: "(Màn hình đang trống)", "(Screen is empty)";
        screen_auto_tip: "Tự làm mới mỗi 2 giây khi agent đang chạy", "Auto-refreshes every 2s while running";
        input_hint: "Nhập tin nhắn hoặc lệnh cho agent…", "Enter a message or command for the agent…";
        send_msg_btn: "Gửi tin nhắn", "Send message";
        type_enter_btn: "Gõ lệnh + Enter", "Type + Enter";
        sent_msg: "Đã gửi tin nhắn tới {target}.", "Sent message to {target}.";
        typed_msg: "Đã gõ lệnh tới {target}.", "Typed command to {target}.";

        sec_mesh: "Mạng đa máy SSH", "SSH Agent Mesh";
        sec_mesh_help: "Thêm và kết nối các máy từ xa qua SSH để chạy và điều phối agent trên nhiều máy từ một nơi.", "Add and connect remote SSH hosts to launch and orchestrate agents across machines from one place.";
        no_machines: "Chưa có máy SSH nào.", "No SSH machines configured.";
        connect_btn: "Kết nối", "Connect";
        connected_msg: "Đã kết nối tới {m}.", "Connected to {m}.";
        machine_name_label: "Tên máy", "Machine name";
        machine_name_hint: "vd. vps-1", "e.g. vps-1";
        ssh_args_label: "Địa chỉ / tham số SSH", "SSH target / args";
        ssh_args_hint: "vd. user@192.168.1.10", "e.g. user@192.168.1.10";
        add_machine_btn: "Thêm máy", "Add machine";
        added_machine_msg: "Đã thêm máy {name}.", "Added machine {name}.";
        err_machine_fields: "Nhập cả tên máy và địa chỉ SSH.", "Enter both a machine name and an SSH target.";
        err_prefix: "Lỗi: {e}", "Error: {e}";
    }
}

struct FullSnapshot {
    enabled: bool,
    status: FacadeStatus,
    agents: Result<Vec<FacadeAgent>, String>,
    machines: Result<Vec<FacadeMachine>, String>,
}

enum ActionResult {
    Installed(Result<facade::BinaryInfo, String>),
    McpToggled(bool, Result<(), String>),
    Launched(Result<String, String>),
    Stopped(bool, Result<String, String>),
    Resumed(Result<String, String>),
    Sent(String, bool, Result<String, String>),
    AddedMachine(String, Result<String, String>),
    ConnectedMachine(String, Result<String, String>),
}

enum PendingAction {
    ToggleMcp(bool),
    Install,
    Launch,
    SelectScreen(String),
    StopAgent(String),
    StopAll,
    ResumeAgent(String),
    SendMessage,
    TypeEnter,
    AddMachine,
    ConnectMachine(String),
}

#[derive(Clone, Default)]
struct McpSummary {
    status: Option<ServerStatus>,
    tool_count: usize,
    error: Option<String>,
}

pub struct FacadePage {
    enabled: bool,
    status: Option<FacadeStatus>,
    agents: Vec<FacadeAgent>,
    agents_error: Option<String>,
    machines: Vec<FacadeMachine>,
    machines_error: Option<String>,
    local_only: bool,

    mcp_view: McpSummary,
    mcp_checked_at: Option<Instant>,

    refresh_busy: bool,
    refresh_slot: Arc<Mutex<Option<FullSnapshot>>>,
    loaded_at: Option<Instant>,
    needs_refresh: bool,

    action_busy: bool,
    installing: bool,
    toggling_mcp: bool,
    launching: bool,
    sending: bool,
    action_slot: Arc<Mutex<Option<ActionResult>>>,

    // Quick launch form
    cli_index: usize,
    launch_name: String,
    launch_workdir: String,
    workdir_prefilled: bool,
    launch_worktree: String,
    launch_machine: String,

    // Live terminal screen
    selected_agent: Option<String>,
    screen_text: String,
    screen_error: Option<String>,
    screen_busy: bool,
    screen_slot: Arc<Mutex<Option<(String, Result<String, String>)>>>,
    screen_loaded_at: Option<Instant>,
    screen_force: bool,
    input_text: String,
    copied_at: Option<Instant>,

    // SSH mesh form
    mesh_name: String,
    mesh_ssh: String,

    // Feedback banner: (message, is_error)
    msg: Option<(String, bool)>,
    last_frame: u64,
}

impl Default for FacadePage {
    fn default() -> Self {
        let default_cli = facade::BUILTIN_CLIS
            .iter()
            .position(|(id, _)| *id == "claude")
            .unwrap_or(0);
        Self {
            enabled: false,
            status: None,
            agents: Vec::new(),
            agents_error: None,
            machines: Vec::new(),
            machines_error: None,
            local_only: true,
            mcp_view: McpSummary::default(),
            mcp_checked_at: None,
            refresh_busy: false,
            refresh_slot: Arc::new(Mutex::new(None)),
            loaded_at: None,
            needs_refresh: true,
            action_busy: false,
            installing: false,
            toggling_mcp: false,
            launching: false,
            sending: false,
            action_slot: Arc::new(Mutex::new(None)),
            cli_index: default_cli,
            launch_name: String::new(),
            launch_workdir: String::new(),
            workdir_prefilled: false,
            launch_worktree: String::new(),
            launch_machine: String::new(),
            selected_agent: None,
            screen_text: String::new(),
            screen_error: None,
            screen_busy: false,
            screen_slot: Arc::new(Mutex::new(None)),
            screen_loaded_at: None,
            screen_force: false,
            input_text: String::new(),
            copied_at: None,
            mesh_name: String::new(),
            mesh_ssh: String::new(),
            msg: None,
            last_frame: 0,
        }
    }
}

impl FacadePage {
    /// Selects an agent (e.g. from the chat composer's `facade_dock`) and
    /// immediately fetches its live terminal screen on the next frame.
    pub fn select_agent(&mut self, reference: String) {
        self.selected_agent = Some(reference);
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
    ) {
        let t = FacadeTr::get(lang);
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
            self.mcp_checked_at = None;
            if self.selected_agent.is_some() {
                self.screen_force = true;
            }
        }
        self.last_frame = frame;

        self.poll_results(t, rt, state, ui.ctx());
        self.poll_mcp(state);

        let auto_refresh_due = self.loaded_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(8));
        if (self.needs_refresh || auto_refresh_due) && !self.refresh_busy {
            self.spawn_refresh(rt, state, ui.ctx());
        }

        let selected_running = self.selected_is_running();
        if let Some(target) = self.selected_agent.clone() {
            let screen_due = self.screen_force
                || (selected_running
                    && self
                        .screen_loaded_at
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(2)));
            if screen_due && !self.screen_busy {
                self.spawn_read_screen(rt, state, ui.ctx(), target);
            }
        }

        // Keep periodic screen refresh / MCP polling alive without tight spinning.
        if self.refresh_busy
            || self.action_busy
            || self.screen_busy
            || self.mcp_view.status == Some(ServerStatus::Connecting)
        {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else if selected_running {
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        } else if self.status.as_ref().is_some_and(|s| s.installed) {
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

        style::scroll_gutter(ui);
        egui::ScrollArea::vertical()
            .id_salt("facade-page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let width = (ui.available_width() - 16.0).min(880.0);
                let pad = ((ui.available_width() - width) / 2.0).max(0.0);
                ui.horizontal(|ui| {
                    ui.add_space(pad);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        ui.add_space(6.0);

                        style::page_header(ui, Icon::DELEGATION, t.title, Some(t.subtitle), |ui| {
                            if self.refresh_busy {
                                style::spinner(ui, 15.0);
                                ui.add_space(4.0);
                            }
                            ui.add_enabled_ui(!self.refresh_busy, |ui| {
                                if style::secondary_button(ui, Some(Icon::REFRESH), t.refresh).clicked() {
                                    do_refresh = true;
                                }
                            });
                        });

                        if let Some((text, is_err)) = self.msg.clone() {
                            self.banner(ui, t, &p, &text, is_err);
                            ui.add_space(10.0);
                        }

                        self.status_section(ui, t, &p, &mut pending);
                        self.launch_section(ui, t, &p, &mut pending);
                        self.agents_section(ui, t, &p, &mut pending, &mut do_refresh);
                        self.mesh_section(ui, t, &p, &mut pending);
                        ui.add_space(16.0);
                    });
                });
            });

        if do_refresh && !self.refresh_busy {
            self.spawn_refresh(rt, state, ui.ctx());
        }
        for action in pending {
            self.apply_action(action, t, rt, state, ui.ctx());
        }
    }

    fn selected_is_running(&self) -> bool {
        let Some(sel) = self.selected_agent.as_deref() else {
            return false;
        };
        self.agents.iter().any(|a| agent_target(a) == sel && a.running)
    }

    fn set_info(&mut self, text: impl Into<String>) {
        self.msg = Some((text.into(), false));
    }

    fn set_error(&mut self, text: impl Into<String>) {
        self.msg = Some((text.into(), true));
    }

    fn banner(&mut self, ui: &mut egui::Ui, t: &FacadeTr, p: &Palette, text: &str, is_err: bool) {
        let (bg, fg, icon) = if is_err {
            (p.danger_bg, p.danger, Icon::ALERT)
        } else {
            (p.secondary, p.fg, Icon::CHECK)
        };
        egui::Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, if is_err { p.danger.gamma_multiply(0.35) } else { p.border }))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    icons::show(ui, icon, 15.0, if is_err { p.danger } else { p.ok });
                    ui.add(
                        egui::Label::new(RichText::new(text).size(12.5).color(fg))
                            .wrap()
                            .selectable(true),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::icon_button(ui, Icon::X, t.close).clicked() {
                            self.msg = None;
                        }
                    });
                });
            });
    }

    // ------------------------------------------------------------ polling

    fn poll_mcp(&mut self, state: &Arc<AppState>) {
        if !self
            .mcp_checked_at
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(700))
        {
            return;
        }
        if let Some(views) = state.mcp.try_snapshot() {
            self.mcp_checked_at = Some(Instant::now());
            if let Some(v) = views.into_iter().find(|v| v.name == facade::MCP_SERVER_NAME) {
                self.mcp_view = McpSummary {
                    status: Some(v.status),
                    tool_count: v.tools.len(),
                    error: v.error,
                };
            } else {
                self.mcp_view = McpSummary::default();
            }
        }
    }

    fn poll_results(
        &mut self,
        t: &FacadeTr,
        rt: &Runtime,
        state: &Arc<AppState>,
        ctx: &egui::Context,
    ) {
        let refresh = self.refresh_slot.lock().unwrap().take();
        if let Some(snap) = refresh {
            self.refresh_busy = false;
            self.loaded_at = Some(Instant::now());
            self.enabled = snap.enabled;
            self.status = Some(snap.status);
            match snap.agents {
                Ok(list) => {
                    self.agents = list;
                    self.agents_error = None;
                }
                Err(e) => {
                    self.agents_error = Some(e);
                }
            }
            match snap.machines {
                Ok(list) => {
                    self.machines = list;
                    self.machines_error = None;
                }
                Err(e) => {
                    self.machines_error = Some(e);
                }
            }
        }

        let screen = self.screen_slot.lock().unwrap().take();
        if let Some((target, res)) = screen {
            self.screen_busy = false;
            self.screen_loaded_at = Some(Instant::now());
            if self.selected_agent.as_deref() == Some(target.as_str()) {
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
            self.installing = false;
            self.toggling_mcp = false;
            self.launching = false;
            self.sending = false;
            match res {
                ActionResult::Installed(Ok(info)) => {
                    let ver = info
                        .version
                        .unwrap_or_else(|| facade::RELEASE_VERSION.to_string());
                    self.set_info(t.installed_msg.replace("{v}", &ver));
                    self.needs_refresh = true;
                    self.mcp_checked_at = None;
                    // If MCP is already enabled, trigger a resync right away.
                    if self.enabled {
                        let st = state.clone();
                        let ctx = ctx.clone();
                        rt.spawn(async move {
                            let cfg = st.config.read().await.clone();
                            st.mcp.sync_from_config(&st.http, &cfg).await;
                            ctx.request_repaint();
                        });
                    }
                }
                ActionResult::Installed(Err(e)) => self.set_error(t.err_prefix.replace("{e}", &e)),
                ActionResult::McpToggled(on, Ok(())) => {
                    self.enabled = on;
                    self.set_info(if on { t.mcp_enabled_msg } else { t.mcp_disabled_msg });
                    self.mcp_checked_at = None;
                    self.needs_refresh = true;
                }
                ActionResult::McpToggled(_, Err(e)) => {
                    self.set_error(t.err_prefix.replace("{e}", &e));
                    self.needs_refresh = true;
                }
                ActionResult::Launched(Ok(out)) => {
                    let detail = if out.trim().is_empty() { "OK" } else { out.trim() };
                    self.set_info(t.launched_msg.replace("{m}", detail));
                    self.launch_name.clear();
                    self.launch_worktree.clear();
                    self.needs_refresh = true;
                }
                ActionResult::Launched(Err(e)) => self.set_error(t.err_prefix.replace("{e}", &e)),
                ActionResult::Stopped(all, Ok(out)) => {
                    if all {
                        self.set_info(t.stopped_all_msg);
                    } else {
                        let detail = if out.trim().is_empty() { "OK" } else { out.trim() };
                        self.set_info(t.stopped_msg.replace("{m}", detail));
                    }
                    self.needs_refresh = true;
                }
                ActionResult::Stopped(_, Err(e)) => self.set_error(t.err_prefix.replace("{e}", &e)),
                ActionResult::Resumed(Ok(out)) => {
                    let detail = if out.trim().is_empty() { "OK" } else { out.trim() };
                    self.set_info(t.resumed_msg.replace("{m}", detail));
                    self.needs_refresh = true;
                }
                ActionResult::Resumed(Err(e)) => self.set_error(t.err_prefix.replace("{e}", &e)),
                ActionResult::Sent(target, typed, Ok(_)) => {
                    self.input_text.clear();
                    let tmpl = if typed { t.typed_msg } else { t.sent_msg };
                    self.set_info(tmpl.replace("{target}", &target));
                    self.screen_force = true;
                }
                ActionResult::Sent(_, _, Err(e)) => self.set_error(t.err_prefix.replace("{e}", &e)),
                ActionResult::AddedMachine(name, Ok(_)) => {
                    self.mesh_name.clear();
                    self.mesh_ssh.clear();
                    self.set_info(t.added_machine_msg.replace("{name}", &name));
                    self.needs_refresh = true;
                }
                ActionResult::AddedMachine(_, Err(e)) => self.set_error(t.err_prefix.replace("{e}", &e)),
                ActionResult::ConnectedMachine(name, Ok(_)) => {
                    self.set_info(t.connected_msg.replace("{m}", &name));
                    self.needs_refresh = true;
                }
                ActionResult::ConnectedMachine(_, Err(e)) => {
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
        rt.spawn(async move {
            let cfg = st.config.read().await.clone();
            let enabled = Settings::from_config(&cfg).enabled;
            let status = facade::status(&cfg).await;
            let (agents, machines) = if status.installed {
                let a = facade::list_agents(&cfg, local_only).await;
                let m = facade::list_machines(&cfg).await;
                (a, m)
            } else {
                (Ok(Vec::new()), Ok(Vec::new()))
            };
            *out.lock().unwrap() = Some(FullSnapshot {
                enabled,
                status,
                agents,
                machines,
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
            let res = facade::read_screen(&cfg, &target, 80).await;
            *out.lock().unwrap() = Some((target, res));
            ctx.request_repaint();
        });
    }

    fn apply_action(
        &mut self,
        action: PendingAction,
        t: &FacadeTr,
        rt: &Runtime,
        state: &Arc<AppState>,
        ctx: &egui::Context,
    ) {
        match action {
            PendingAction::SelectScreen(target) => {
                self.select_agent(target);
            }
            PendingAction::ToggleMcp(on) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                self.toggling_mcp = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let save_res = {
                        let mut c = st.config.write().await;
                        let mut s = Settings::from_config(&c);
                        s.enabled = on;
                        s.write(&mut c);
                        save_config(&c).map(|_| c.clone()).map_err(|e| e.to_string())
                    };
                    let res = match save_res {
                        Ok(cfg) => {
                            st.mcp.sync_from_config(&st.http, &cfg).await;
                            Ok(())
                        }
                        Err(e) => Err(e),
                    };
                    *out.lock().unwrap() = Some(ActionResult::McpToggled(on, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::Install => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                self.installing = true;
                self.msg = None;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let res = facade::install_latest(&st.http).await;
                    *out.lock().unwrap() = Some(ActionResult::Installed(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::Launch => {
                if self.action_busy {
                    return;
                }
                let Some((cli, _)) = facade::BUILTIN_CLIS.get(self.cli_index) else {
                    return;
                };
                let cli = (*cli).to_string();
                let name = non_empty(&self.launch_name);
                let workdir = non_empty(&self.launch_workdir).map(PathBuf::from);
                let worktree = non_empty(&self.launch_worktree);
                let machine = non_empty(&self.launch_machine);
                self.action_busy = true;
                self.launching = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = facade::start_agent(
                        &cfg,
                        &cli,
                        name.as_deref(),
                        workdir.as_deref(),
                        worktree.as_deref(),
                        machine.as_deref(),
                        &[],
                    )
                    .await;
                    *out.lock().unwrap() = Some(ActionResult::Launched(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::StopAgent(target) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = facade::stop_agent(&cfg, &target, false).await;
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
                    let res = facade::stop_agent(&cfg, "", true).await;
                    *out.lock().unwrap() = Some(ActionResult::Stopped(true, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::ResumeAgent(target) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = facade::resume_agent(&cfg, &target).await;
                    *out.lock().unwrap() = Some(ActionResult::Resumed(res));
                    ctx.request_repaint();
                });
            }
            PendingAction::SendMessage | PendingAction::TypeEnter => {
                if self.action_busy {
                    return;
                }
                let Some(target) = self.selected_agent.clone() else {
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
                        facade::type_text(&cfg, &target, &text, true).await
                    } else {
                        facade::send_message(&cfg, &target, &text).await
                    };
                    *out.lock().unwrap() = Some(ActionResult::Sent(target, typed, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::AddMachine => {
                let name = self.mesh_name.trim().to_string();
                let ssh_args = split_args(&self.mesh_ssh);
                if name.is_empty() || ssh_args.is_empty() {
                    self.set_error(t.err_machine_fields);
                    return;
                }
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = facade::add_machine(&cfg, &name, &ssh_args).await;
                    *out.lock().unwrap() = Some(ActionResult::AddedMachine(name, res));
                    ctx.request_repaint();
                });
            }
            PendingAction::ConnectMachine(name) => {
                if self.action_busy {
                    return;
                }
                self.action_busy = true;
                let st = state.clone();
                let out = self.action_slot.clone();
                let ctx = ctx.clone();
                rt.spawn(async move {
                    let cfg = st.config.read().await.clone();
                    let res = facade::connect_machine(&cfg, &name).await;
                    *out.lock().unwrap() = Some(ActionResult::ConnectedMachine(name, res));
                    ctx.request_repaint();
                });
            }
        }
    }

    // ------------------------------------------------------------ sections

    fn status_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &FacadeTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
    ) {
        let status = self.status.clone();
        let installed = status.as_ref().is_some_and(|s| s.installed);
        let daemon_on = status.as_ref().is_some_and(|s| s.daemon_running);

        let (mcp_text, mcp_fg, mcp_bg) = match &self.mcp_view.status {
            Some(ServerStatus::Connected) => {
                let text = if self.mcp_view.tool_count > 0 {
                    format!(
                        "{} {}",
                        t.mcp_connected,
                        t.mcp_tools_suffix
                            .replace("{n}", &self.mcp_view.tool_count.to_string())
                    )
                } else {
                    t.mcp_connected.to_string()
                };
                (text, p.ok, p.ok.gamma_multiply(0.14))
            }
            Some(ServerStatus::Connecting) => (
                t.mcp_connecting.to_string(),
                p.warn,
                p.warn.gamma_multiply(0.14),
            ),
            Some(ServerStatus::Failed) => (
                t.mcp_failed.to_string(),
                p.danger,
                p.danger.gamma_multiply(0.14),
            ),
            Some(ServerStatus::AuthorizationRequired) => (
                t.mcp_auth.to_string(),
                p.warn,
                p.warn.gamma_multiply(0.14),
            ),
            None => (t.mcp_disconnected.to_string(), p.muted_fg, p.secondary),
        };
        let mcp_tip = self.mcp_view.error.clone();

        style::section(
            ui,
            t.sec_status,
            None,
            Some(t.sec_status_help),
            |ui| {
                let b = style::badge(ui, &mcp_text, mcp_fg, mcp_bg);
                if let Some(err) = mcp_tip.as_deref() {
                    b.on_hover_text(err);
                }
                ui.label(RichText::new(t.mcp_label).size(12.0).color(p.muted_fg));
                ui.add_space(6.0);
                if daemon_on {
                    style::badge(ui, t.daemon_running, p.ok, p.ok.gamma_multiply(0.14));
                } else {
                    style::badge(ui, t.daemon_idle, p.muted_fg, p.secondary);
                }
                ui.label(RichText::new(t.daemon_label).size(12.0).color(p.muted_fg));
            },
            |ui| {
                if let Some(st) = &status {
                    let version_display = if !st.installed {
                        t.not_installed.to_string()
                    } else if st.version.trim().is_empty() {
                        format!("v{}", facade::RELEASE_VERSION)
                    } else {
                        st.version.trim().to_string()
                    };

                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("{}:", t.version_label)).size(12.5).color(p.muted_fg));
                        ui.label(style::strong(&version_display, 13.0).color(if st.installed { p.fg } else { p.warn }));
                        if st.installed {
                            ui.add_space(16.0);
                            ui.label(RichText::new(format!("{}:", t.agents_count_label)).size(12.5).color(p.muted_fg));
                            ui.label(style::strong(st.agent_count.to_string(), 13.0).color(p.fg));
                        }
                    });

                    if let Some(path) = &st.facade_path {
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{}:", t.source_label)).size(12.0).color(p.muted_fg));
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
                    if let Some(mcp_path) = &st.mcp_path {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{}:", t.mcp_path_label)).size(12.0).color(p.muted_fg));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(mcp_path.display().to_string())
                                        .monospace()
                                        .size(11.5)
                                        .color(p.muted_fg),
                                )
                                .wrap()
                                .selectable(true),
                            );
                        });
                    }
                    if !st.home.trim().is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{}:", t.home_label)).size(12.0).color(p.muted_fg));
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
                } else {
                    ui.horizontal(|ui| {
                        style::spinner(ui, 14.0);
                        ui.label(RichText::new(t.refreshing).size(12.5).color(p.muted_fg));
                    });
                }

                style::row_rule(ui);

                let mut on = self.enabled;
                ui.add_enabled_ui(!self.action_busy, |ui| {
                    if style::toggle_row(ui, &mut on, t.mcp_toggle).changed() {
                        pending.push(PendingAction::ToggleMcp(on));
                    }
                });
                if self.toggling_mcp {
                    ui.horizontal(|ui| {
                        style::spinner(ui, 13.0);
                        ui.label(RichText::new(t.mcp_saving).size(12.0).color(p.muted_fg));
                    });
                }

                if status.is_some() && !installed {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let label = t.install_btn.replace("{v}", facade::RELEASE_VERSION);
                        if self.installing {
                            style::spinner(ui, 15.0);
                            ui.label(RichText::new(t.installing).size(12.5).color(p.muted_fg));
                        } else {
                            ui.add_enabled_ui(!self.action_busy, |ui| {
                                if style::primary_button(ui, Some(Icon::DOWNLOAD), &label).clicked() {
                                    pending.push(PendingAction::Install);
                                }
                            });
                        }
                    });
                }
            },
        );
    }

    fn launch_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &FacadeTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
    ) {
        let installed = self.status.as_ref().is_some_and(|s| s.installed);

        style::section(
            ui,
            t.sec_launch,
            None,
            Some(t.sec_launch_help),
            |_| {},
            |ui| {
                ui.add_enabled_ui(installed && !self.launching, |ui| {
                    egui::Grid::new("facade-launch-grid")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new(t.cli_label).size(13.0).color(p.muted_fg));
                            let current_label = facade::BUILTIN_CLIS
                                .get(self.cli_index)
                                .map(|(id, label)| {
                                    if label.is_empty() {
                                        (*id).to_string()
                                    } else {
                                        format!("{label} ({id})")
                                    }
                                })
                                .unwrap_or_default();
                            style::combo("facade-cli")
                                .width(280.0)
                                .selected_text(current_label)
                                .show_ui(ui, |ui| {
                                    for (idx, (id, label)) in facade::BUILTIN_CLIS.iter().enumerate() {
                                        let text = if label.is_empty() {
                                            (*id).to_string()
                                        } else {
                                            format!("{label} ({id})")
                                        };
                                        style::menu_value(ui, &mut self.cli_index, idx, text);
                                    }
                                });
                            ui.end_row();

                            ui.label(RichText::new(t.name_label).size(13.0).color(p.muted_fg));
                            ui.add(
                                style::line_edit(&mut self.launch_name)
                                    .hint_text(t.name_hint)
                                    .desired_width(280.0),
                            );
                            ui.end_row();

                            ui.label(RichText::new(t.workdir_label).size(13.0).color(p.muted_fg));
                            let wd_w = (ui.available_width() - 8.0).clamp(240.0, 560.0);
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
                                    .desired_width(280.0),
                            );
                            ui.end_row();

                            ui.label(RichText::new(t.machine_label).size(13.0).color(p.muted_fg));
                            ui.horizontal(|ui| {
                                ui.add(
                                    style::line_edit(&mut self.launch_machine)
                                        .hint_text(t.machine_hint)
                                        .desired_width(220.0),
                                );
                                if !self.machines.is_empty() {
                                    let sel = if self.launch_machine.trim().is_empty() {
                                        "Local"
                                    } else {
                                        self.launch_machine.trim()
                                    };
                                    style::combo("facade-launch-machine-pick")
                                        .width(140.0)
                                        .selected_text(sel)
                                        .show_ui(ui, |ui| {
                                            style::menu_value(
                                                ui,
                                                &mut self.launch_machine,
                                                String::new(),
                                                "Local",
                                            );
                                            for m in &self.machines {
                                                style::menu_value(
                                                    ui,
                                                    &mut self.launch_machine,
                                                    m.name.clone(),
                                                    &m.name,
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

    fn agents_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &FacadeTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
        do_refresh: &mut bool,
    ) {
        let count = self.agents.len();
        let can_stop_all = count > 0 && !self.action_busy;
        let local_only = self.local_only;
        let mut next_local = local_only;
        let mut stop_all = false;

        style::section(
            ui,
            t.sec_agents,
            Some(count),
            Some(t.sec_agents_help),
            |ui| {
                ui.add_enabled_ui(can_stop_all, |ui| {
                    if style::row_action(ui, Icon::STOP, t.stop_all, true).clicked() {
                        stop_all = true;
                    }
                });
                ui.add_space(8.0);
                let cur = if local_only { 0 } else { 1 };
                if let Some(i) = style::segmented(ui, "facade-scope", &[t.filter_local, t.filter_all], cur) {
                    next_local = i == 0;
                }
            },
            |ui| {
                if let Some(err) = &self.agents_error {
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

                if self.agents.is_empty() {
                    style::empty_state(ui, Icon::BOT, t.no_agents);
                } else {
                    let sel = self.selected_agent.clone();
                    let busy = self.action_busy;
                    for (idx, agent) in self.agents.iter().enumerate() {
                        if idx > 0 {
                            style::row_rule(ui);
                        }
                        let target = agent_target(agent).to_string();
                        let is_selected = sel.as_deref() == Some(target.as_str());
                        agent_row(ui, t, p, agent, is_selected, busy, &target, pending);
                    }
                }

                if let Some(target) = self.selected_agent.clone() {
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
        t: &FacadeTr,
        p: &Palette,
        target: &str,
        pending: &mut Vec<PendingAction>,
    ) {
        let agent = self
            .agents
            .iter()
            .find(|a| agent_target(a) == target)
            .cloned();
        let running = agent.as_ref().is_some_and(|a| a.running);
        let display_name = agent
            .as_ref()
            .map(agent_display_name)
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
                    ui.label(style::strong(format!("{} · {display_name}", t.screen_title), 13.5).color(p.fg));
                    style::dot(ui, if running { p.ok } else { p.muted_fg });
                    if running {
                        ui.label(RichText::new(t.screen_auto_tip).size(11.5).color(p.muted_fg));
                    }
                    if self.screen_busy {
                        style::spinner(ui, 13.0);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::icon_button(ui, Icon::X, t.close).clicked() {
                            self.selected_agent = None;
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
                            .id_salt(("facade-screen", target))
                            .max_height(320.0)
                            .auto_shrink([false, false])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if let Some(err) = &self.screen_error {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(err).monospace().size(12.0).color(p.danger),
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
                ui.horizontal(|ui| {
                    let input_w = (ui.available_width() - 290.0).max(160.0);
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

    fn mesh_section(
        &mut self,
        ui: &mut egui::Ui,
        t: &FacadeTr,
        p: &Palette,
        pending: &mut Vec<PendingAction>,
    ) {
        let count = self.machines.len();
        style::section(
            ui,
            t.sec_mesh,
            Some(count),
            Some(t.sec_mesh_help),
            |_| {},
            |ui| {
                if let Some(err) = &self.machines_error {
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

                if self.machines.is_empty() {
                    style::empty_state(ui, Icon::GLOBE, t.no_machines);
                } else {
                    for (idx, m) in self.machines.iter().enumerate() {
                        if idx > 0 {
                            style::row_rule(ui);
                        }
                        let lower = m.state.to_ascii_lowercase();
                        let online = lower.contains("connected")
                            || lower.contains("online")
                            || lower.contains("running")
                            || lower.contains("ok");
                        let dot_color = if online { p.ok } else { p.muted_fg };
                        let row_resp = ui.horizontal(|ui| {
                            style::dot(ui, dot_color);
                            ui.label(style::strong(&m.name, 13.5).color(p.fg));
                            if !m.host.is_empty() {
                                ui.label(RichText::new(&m.host).monospace().size(12.0).color(p.muted_fg));
                            }
                            if !m.state.is_empty() {
                                style::badge(
                                    ui,
                                    &m.state,
                                    if online { p.ok } else { p.muted_fg },
                                    if online { p.ok.gamma_multiply(0.14) } else { p.secondary },
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_enabled_ui(!self.action_busy, |ui| {
                                    if style::row_action(ui, Icon::PLUG, t.connect_btn, false).clicked() {
                                        pending.push(PendingAction::ConnectMachine(m.name.clone()));
                                    }
                                });
                            });
                        });
                        if !m.raw.trim().is_empty() {
                            row_resp.response.on_hover_text(m.raw.trim());
                        }
                    }
                }

                style::row_rule(ui);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(t.machine_name_label).size(12.5).color(p.muted_fg));
                    ui.add(
                        style::line_edit(&mut self.mesh_name)
                            .hint_text(t.machine_name_hint)
                            .desired_width(140.0),
                    );
                    ui.add_space(6.0);
                    ui.label(RichText::new(t.ssh_args_label).size(12.5).color(p.muted_fg));
                    ui.add(
                        style::line_edit(&mut self.mesh_ssh)
                            .hint_text(t.ssh_args_hint)
                            .desired_width(240.0),
                    );
                    let ready = !self.mesh_name.trim().is_empty()
                        && !self.mesh_ssh.trim().is_empty()
                        && !self.action_busy;
                    ui.add_enabled_ui(ready, |ui| {
                        if style::primary_button(ui, Some(Icon::PLUS), t.add_machine_btn).clicked()
                        {
                            pending.push(PendingAction::AddMachine);
                        }
                    });
                });
            },
        );
    }
}

fn agent_row(
    ui: &mut egui::Ui,
    t: &FacadeTr,
    p: &Palette,
    agent: &FacadeAgent,
    selected: bool,
    busy: bool,
    target: &str,
    pending: &mut Vec<PendingAction>,
) {
    let dot_color = if agent.running { p.ok } else { p.muted_fg };
    let display = agent_display_name(agent);
    let state_text = if !agent.state.trim().is_empty() {
        agent.state.trim()
    } else if agent.running {
        t.state_running
    } else {
        t.state_stopped
    };
    let bg = if selected { p.accent_soft } else { Color32::TRANSPARENT };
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
                if !agent.reference.is_empty() && agent.reference != display {
                    ui.label(RichText::new(&agent.reference).monospace().size(11.5).color(p.muted_fg));
                }
                if !agent.cli.is_empty() {
                    style::badge(ui, &agent.cli, p.link, p.accent_soft);
                }
                if !agent.machine.is_empty() {
                    style::badge(ui, &agent.machine, p.muted_fg, p.secondary);
                }
                style::badge(
                    ui,
                    state_text,
                    if agent.running { p.ok } else { p.muted_fg },
                    if agent.running { p.ok.gamma_multiply(0.14) } else { p.secondary },
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(!busy, |ui| {
                        if agent.running {
                            if style::row_action(ui, Icon::STOP, t.btn_stop, true).clicked() {
                                pending.push(PendingAction::StopAgent(target.to_string()));
                            }
                        } else if style::row_action(ui, Icon::PLAY, t.btn_resume, false).clicked() {
                            pending.push(PendingAction::ResumeAgent(target.to_string()));
                        }
                    });
                    if style::row_action(ui, Icon::TERMINAL, t.btn_screen, false).clicked() {
                        pending.push(PendingAction::SelectScreen(target.to_string()));
                    }
                });
            });

            if !agent.workdir.is_empty() || !agent.summary.is_empty() {
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    if !agent.workdir.is_empty() {
                        let shown = truncate_middle(&agent.workdir, 56);
                        ui.add(
                            egui::Label::new(RichText::new(shown).monospace().size(11.5).color(p.muted_fg))
                                .truncate(),
                        )
                        .on_hover_text(&agent.workdir);
                    }
                    if !agent.summary.is_empty() {
                        ui.add(
                            egui::Label::new(RichText::new(&agent.summary).size(12.0).color(p.muted_fg))
                                .truncate(),
                        )
                        .on_hover_text(&agent.summary);
                    }
                });
            }
        });
}

fn agent_target(a: &FacadeAgent) -> &str {
    if !a.reference.is_empty() {
        &a.reference
    } else if !a.id.is_empty() {
        &a.id
    } else {
        &a.name
    }
}

fn agent_display_name(a: &FacadeAgent) -> String {
    if !a.name.is_empty() {
        a.name.clone()
    } else if !a.reference.is_empty() {
        a.reference.clone()
    } else {
        a.id.clone()
    }
}

fn non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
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
