//! The "Skills & apps" page (main area, opened from the sidebar), with three
//! tabs: installed skills, the skill marketplace and CLI apps.
//!
//! Disk and config reads happen on the UI thread (they are quick); anything
//! that touches the network or runs a command goes to the runtime with
//! `rt.spawn` and writes its result into a shared slot the UI reads.

#[path = "skills_cli_tab.rs"]
mod cli;
#[path = "skills_market_tab.rs"]
mod market;

use eframe::egui::{self, Color32, RichText};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use punibot_core::config::save_config;
use punibot_core::runtime::Runtime;
use punibot_core::skills_market;
use punibot_core::state::AppState;
use punibot_core::skills::{for_page, skill_dirs_of_other_clis, SkillInfo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::i18n::Lang;
use crate::platform;
use crate::style;

crate::tr_table! {
    pub struct SkillsTr ("skills") {
        title: "Skill và ứng dụng", "Skills & apps";
        subtitle: "Skill dạy agent cách làm việc; ứng dụng CLI cho agent thêm công cụ.", "Skills teach the agent how to do things; CLI apps give it more tools.";
        tab_installed: "Skill đã cài", "Installed skills";
        tab_market: "Chợ skill", "Marketplace";
        tab_cli: "Ứng dụng CLI", "CLI apps";
        reload: "Tải lại", "Reload";
        cancel: "Huỷ", "Cancel";
        close: "Đóng", "Close";
        error: "Lỗi", "Error";
        loading: "Đang tải…", "Loading…";

        search_installed: "Tìm skill đã cài…", "Search installed skills…";
        filter_all: "Tất cả", "All";
        filter_enabled: "Đang bật", "Enabled";
        filter_disabled: "Đang tắt", "Disabled";
        group_workspace: "Skill của bạn", "Your skills";
        group_plugin: "Từ plugin", "From plugins";
        group_cli: "Từ CLI khác", "From other CLIs";
        cli_skills_help: "Skill mà Claude Code, Codex, Gemini CLI và các CLI khác để trong thư mục người dùng (~/.claude/skills, ~/.agents/skills…). Skill trùng tên với skill có sẵn sẽ được dùng thay cho nó.", "Skills that Claude Code, Codex, Gemini CLI and others keep in your home folder (~/.claude/skills, ~/.agents/skills…). One with the name of a built-in skill is used in its place.";
        cli_skills_tip: "Cho PUNI dùng skill của các CLI khác", "Let PUNI use the skills of other CLIs";
        group_builtin: "Có sẵn", "Built-in";
        source_workspace: "workspace", "workspace";
        source_plugin: "plugin", "plugin";
        source_cli: "CLI khác", "other CLI";
        source_builtin: "có sẵn", "built-in";
        always_on: "luôn bật", "always on";
        always_help: "Nội dung skill này luôn nằm trong prompt hệ thống khi skill được bật.", "While enabled, this skill's instructions are always in the system prompt.";
        for_system: "dành cho {os}", "for {os}";
        for_system_help: "Skill này không dành cho Windows nên PUNI không dùng nó. Bạn vẫn có thể xem hoặc xoá.", "This skill is not made for Windows, so PUNI does not use it. You can still read or delete it.";
        enable_tip: "Bật hoặc tắt skill này cho agent", "Turn this skill on or off for the agent";
        view_md: "Xem SKILL.md", "View SKILL.md";
        open_folder: "Mở thư mục", "Open folder";
        open_skills_folder: "Mở thư mục skills", "Open skills folder";
        delete: "Xoá", "Delete";
        delete_title: "Xoá skill {name}?", "Delete skill {name}?";
        delete_body: "Thư mục này sẽ bị xoá vĩnh viễn. Không thể hoàn tác:", "This folder will be deleted permanently. This cannot be undone:";
        deleted: "Đã xoá {name}.", "Deleted {name}.";
        no_skills: "Không có skill nào khớp.", "No skills match.";
        skills_count: "{n} skill · {on} đang bật", "{n} total · {on} enabled";
        add_hint: "Thêm skill của riêng bạn: tạo một thư mục có file SKILL.md trong {path}.", "Add your own: create a folder with a SKILL.md file in {path}.";
        rendered: "Hiển thị", "Rendered";
        source_view: "Mã nguồn", "Source";

        search_market: "Tìm trên chợ skill (ít nhất 2 ký tự)…", "Search the marketplace (2+ characters)…";
        provider_all: "Tất cả nguồn", "All sources";
        trending: "Thịnh hành", "Trending";
        results_for: "Kết quả cho “{q}”", "Results for “{q}”";
        no_results: "Không tìm thấy skill nào.", "No skills found.";
        installs: "{n} lượt cài", "{n} installs";
        installs_24h: "{n} lượt cài / 24h", "{n} installs / 24h";
        downloads: "{n} lượt tải", "{n} downloads";
        verified: "đã xác minh", "verified";
        install: "Cài", "Install";
        installing: "Đang cài…", "Installing…";
        installed: "Đã cài", "Installed";
        needs_npx: "Cần Node.js (npx) trong PATH để cài từ skills.sh", "Needs Node.js (npx) on PATH to install from skills.sh";
        install_skill_title: "Cài skill {name}?", "Install skill {name}?";
        install_skill_body: "Skill này của bên thứ ba, đến từ {provider} ({source}), có thể chứa hướng dẫn hoặc script chạy được. Chỉ cài skill bạn tin tưởng.", "This third-party skill comes from {provider} ({source}) and may include instructions or executable scripts. Only install skills you trust.";
        will_run: "PUNI sẽ chạy lệnh này:", "PUNI will run this command:";
        will_download: "PUNI sẽ tải file zip của skill từ SkillHub rồi giải nén vào:", "PUNI will download the skill's zip from SkillHub and unpack it into:";
        installed_to: "Đã cài {name}. Skill đã có trong tab Skill đã cài.", "Installed {name}. You can find it under Installed skills.";
        installed_other: "Đã cài {name}, nhưng skill này dành cho {os} nên PUNI không dùng nó trên máy này. Bạn có thể xem hoặc xoá nó trong tab Skill đã cài.", "Installed {name}, but it is made for {os}, so PUNI does not use it on this computer. You can read or delete it under Installed skills.";
        open_page: "Xem trang", "Open page";

        search_cli: "Tìm ứng dụng CLI…", "Search CLI apps…";
        all_categories: "Mọi danh mục", "All categories";
        installed_only: "Chỉ đã cài", "Installed only";
        refresh_catalog: "Làm mới danh mục", "Refresh catalog";
        section_catalog: "Danh mục", "Catalog";
        cli_enable: "Cho agent dùng ứng dụng CLI đã cài (tool run_cli_app)", "Let the agent use installed CLI apps (run_cli_app tool)";
        cli_help: "Ứng dụng CLI được cài vào máy bằng pip hoặc npm (toàn hệ thống); agent gọi chúng qua tool run_cli_app.", "CLI apps are installed on this computer with pip or npm (system-wide); the agent calls them through the run_cli_app tool.";
        mcp_hint: "Máy chủ MCP và preset của chúng nằm ở Cài đặt → MCP.", "MCP servers and their presets are in Settings → MCP.";
        catalog_empty: "Không tải được danh mục. Kiểm tra mạng rồi bấm Làm mới danh mục.", "Could not load the catalog. Check your connection, then click Refresh catalog.";
        no_apps: "Không có ứng dụng nào khớp.", "No apps match.";
        app_count: "{n} ứng dụng · {i} đã cài", "{n} apps · {i} installed";
        show_more: "Hiện thêm ({n})", "Show more ({n})";
        update: "Cập nhật", "Update";
        uninstall: "Gỡ", "Uninstall";
        test: "Thử (--help)", "Test (--help)";
        no_install_cmd: "Không có lệnh cài", "No install command";
        requires: "Cần: {x}", "Requires: {x}";
        entry: "Lệnh: {x}", "Command: {x}";
        not_on_path: "chưa thấy trong PATH", "not found on PATH";
        confirm_install: "Cài {name}?", "Install {name}?";
        confirm_update: "Cập nhật {name}?", "Update {name}?";
        confirm_uninstall: "Gỡ {name}?", "Uninstall {name}?";
        cmd_intro: "PUNI sẽ chạy đúng lệnh này trên máy bạn (qua cmd /C):", "PUNI will run exactly this command on your computer (through cmd /C):";
        cmd_from: "Lệnh lấy từ registry “{source}”:", "Command taken from the “{source}” registry:";
        cmd_warning: "Lệnh này cài phần mềm cho toàn hệ thống. Chỉ tiếp tục nếu bạn tin nguồn này.", "This installs software system-wide. Only continue if you trust this source.";
        no_cmd_install: "Không có lệnh nào được chạy; PUNI chỉ ghi nhận ứng dụng.", "No command will run; PUNI only registers the app.";
        no_cmd_uninstall: "Không có lệnh gỡ nào được chạy: PUNI chỉ quên ứng dụng và xoá skill cli-{name}. Tự gỡ chương trình nếu không cần nữa.", "No uninstall command will run: PUNI only forgets the app and removes its cli-{name} skill. Remove the program yourself if you no longer need it.";
        uninstall_note: "Gỡ xong, PUNI cũng quên ứng dụng và xoá skill cli-{name}.", "Once it is uninstalled, PUNI also forgets the app and removes its cli-{name} skill.";
        run_cmd: "Chạy lệnh", "Run command";
        continue_: "Tiếp tục", "Continue";
        homepage: "Trang chủ", "Homepage";
        working: "Đang chạy…", "Working…";
        checking: "Đang kiểm tra lệnh…", "Checking the command…";
        output: "Kết quả", "Output";
        done_install: "Đã cài {name}.", "Installed {name}.";
        done_update: "Đã cập nhật {name}.", "Updated {name}.";
        done_uninstall: "Đã gỡ {name}.", "Uninstalled {name}.";
    }
}

/// Bumped whenever skills change on disk (install, delete, CLI app
/// install); each tab reloads what it shows when it sees a new value.
pub(crate) type SkillsGen = Arc<AtomicU64>;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Installed,
    Market,
    Cli,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum StatusFilter {
    #[default]
    All,
    Enabled,
    Disabled,
}

#[derive(Default)]
struct InstalledTab {
    skills: Vec<SkillInfo>,
    /// `skills` matches this generation.
    gen: Option<u64>,
    /// `tools.skills.otherClis`, and whether another CLI has a skill folder here.
    other_clis: bool,
    cli_folders: bool,
    filter: String,
    status: StatusFilter,
    /// Skill whose SKILL.md is open in the viewer.
    viewing: Option<SkillInfo>,
    view_source: bool,
    /// (skill name, folder) waiting for the delete confirmation.
    confirm_delete: Option<(String, PathBuf)>,
    /// (ok, text) of the last action.
    msg: Option<(bool, String)>,
    md_cache: CommonMarkCache,
}

#[derive(Default)]
pub struct SkillsPage {
    tab: Tab,
    gen: SkillsGen,
    last_frame: u64,
    /// Agent workspace (`agents.defaults.workspace`), read when the page opens.
    ws: PathBuf,
    installed: InstalledTab,
    market: market::MarketTab,
    cli: cli::CliTab,
}

impl SkillsPage {
    pub fn show(&mut self, ui: &mut egui::Ui, lang: &Lang, rt: &Runtime, state: &Arc<AppState>) {
        let t = SkillsTr::get(lang);
        // The page was hidden for at least one frame: re-read everything.
        let frame = ui.ctx().cumulative_frame_nr();
        if self.last_frame == 0 || frame > self.last_frame + 1 {
            self.ws = PathBuf::from(rt.block_on(async { state.config.read().await.agents.defaults.workspace.clone() }));
            self.installed.gen = None;
            self.cli.on_shown();
        }
        self.last_frame = frame;

        let width = (ui.available_width() - 16.0).min(880.0);
        ui.vertical_centered(|ui| {
            ui.set_max_width(width);
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.add_space(6.0);
                let mut next_tab = None;
                let cur_tab = self.tab;
                style::page_header(ui, crate::icons::Icon::BLOCKS, t.title, Some(t.subtitle), |ui| {
                    let tabs = [Tab::Installed, Tab::Market, Tab::Cli];
                    let current = tabs.iter().position(|x| *x == cur_tab).unwrap_or(0);
                    if let Some(i) = style::segmented(ui, "skills-tabs", &[t.tab_installed, t.tab_market, t.tab_cli], current) {
                        next_tab = Some(tabs[i]);
                    }
                });
                if let Some(tb) = next_tab {
                    self.tab = tb;
                }
                match self.tab {
                    Tab::Installed => self.installed_tab(ui, t, rt, state),
                    Tab::Market => self.market.show(ui, t, rt, state, &self.ws, &self.gen),
                    Tab::Cli => self.cli.show(ui, t, rt, state, &self.gen),
                }
            });
        });
        self.installed_dialogs(ui.ctx(), t, rt, state);
    }

    // -----------------------------------------------------------------------
    // Installed skills

    fn reload_installed(&mut self, ctx: &egui::Context, rt: &Runtime, state: &Arc<AppState>) {
        let (disabled, other_clis) = rt.block_on(async {
            let c = state.config.read().await;
            (c.agents.defaults.disabled_skills.clone(), c.tools.skills.other_clis)
        });
        self.installed.other_clis = other_clis;
        self.installed.cli_folders = skill_dirs_of_other_clis().iter().any(|d| d.is_dir());
        self.installed.skills = for_page(&self.ws, &disabled, other_clis);
        for s in &self.installed.skills {
            crate::fonts::ensure_for(ctx, &s.raw_markdown);
        }
        self.installed.gen = Some(self.gen.load(Ordering::Relaxed));
    }

    fn set_enabled(&mut self, rt: &Runtime, state: &Arc<AppState>, name: &str, on: bool) {
        let res = rt.block_on(async {
            let mut c = state.config.write().await;
            punibot_core::skills::switch(&mut c.agents.defaults.disabled_skills, name, on);
            save_config(&c).map_err(|e| e.to_string())
        });
        match res {
            Ok(()) => {
                for s in self.installed.skills.iter_mut().filter(|s| s.name == name && s.runs_here()) {
                    s.enabled = on;
                }
            }
            Err(e) => self.installed.msg = Some((false, e)),
        }
    }

    /// Offers the skills of other CLIs to the model, or no longer.
    fn set_other_clis(&mut self, ctx: &egui::Context, rt: &Runtime, state: &Arc<AppState>, on: bool) {
        let res = rt.block_on(async {
            let mut c = state.config.write().await;
            c.tools.skills.other_clis = on;
            save_config(&c).map_err(|e| e.to_string())
        });
        if let Err(e) = res {
            self.installed.msg = Some((false, e));
        }
        self.reload_installed(ctx, rt, state);
    }

    fn installed_tab(&mut self, ui: &mut egui::Ui, t: &SkillsTr, rt: &Runtime, state: &Arc<AppState>) {
        if self.installed.gen != Some(self.gen.load(Ordering::Relaxed)) {
            self.reload_installed(ui.ctx(), rt, state);
        }
        let p = style::palette(ui);
        let tab = &mut self.installed;
        let skills_dir = self.ws.join("skills");

        let mut reload = false;
        let on = tab.skills.iter().filter(|s| s.enabled).count();
        let counts = [(StatusFilter::All, t.filter_all, tab.skills.len()), (StatusFilter::Enabled, t.filter_enabled, on), (StatusFilter::Disabled, t.filter_disabled, tab.skills.len() - on)];
        let chips = |ui: &mut egui::Ui, status: &mut StatusFilter| {
            style::seg_track(ui, |ui| {
                for (which, label, n) in counts {
                    if style::seg_chip(ui, *status == which, &format!("{label} {n}")).clicked() {
                        *status = which;
                    }
                }
            });
        };
        // Search, filter and buttons need this much; else the filter goes below.
        let narrow = ui.available_width() < 640.0;
        ui.horizontal(|ui| {
            let search = if narrow { (ui.available_width() - 84.0).max(120.0) } else { 260.0 };
            style::search_input(ui, "skills-installed-search", &mut tab.filter, t.search_installed, search);
            if !narrow {
                chips(ui, &mut tab.status);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::icon_button(ui, crate::icons::Icon::REFRESH, t.reload).clicked() {
                    reload = true;
                }
                if style::icon_button(ui, crate::icons::Icon::FOLDER, t.open_skills_folder).clicked() {
                    let _ = std::fs::create_dir_all(&skills_dir);
                    platform::open(&skills_dir.to_string_lossy());
                }
            });
        });
        if narrow {
            ui.horizontal(|ui| chips(ui, &mut tab.status));
        }
        if let Some((ok, m)) = &tab.msg {
            ui.add(egui::Label::new(RichText::new(m).small().color(if *ok { p.ok } else { p.danger })).selectable(true));
        }
        ui.add_space(4.0);

        let needle = tab.filter.trim().to_lowercase();
        let visible: Vec<SkillInfo> = tab
            .skills
            .iter()
            .filter(|s| match tab.status {
                StatusFilter::All => true,
                StatusFilter::Enabled => s.enabled,
                StatusFilter::Disabled => !s.enabled,
            })
            .filter(|s| needle.is_empty() || s.name.to_lowercase().contains(&needle) || s.description.to_lowercase().contains(&needle) || shown_description(s).to_lowercase().contains(&needle))
            .cloned()
            .collect();

        let mut toggled: Option<(String, bool)> = None;
        let mut toggled_clis: Option<bool> = None;
        style::scroll_gutter(ui);
        egui::ScrollArea::vertical().id_salt("skills-installed").auto_shrink([false, false]).show(ui, |ui| {
            if visible.is_empty() {
                style::empty_state(ui, crate::icons::Icon::BLOCKS, t.no_skills);
            }
            for (source, label) in [("workspace", t.group_workspace), ("plugin", t.group_plugin), ("cli", t.group_cli), ("builtin", t.group_builtin)] {
                let group: Vec<&SkillInfo> = visible.iter().filter(|s| s.source == source).collect();
                // Switched off they are not in the list, but the switch has to be.
                let switch = source == "cli" && tab.cli_folders && needle.is_empty() && tab.status == StatusFilter::All;
                if group.is_empty() && !switch {
                    continue;
                }
                let on = group.iter().filter(|s| s.enabled).count();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(label).size(11.5).family(crate::style::sb()).color(p.muted_fg));
                    if !group.is_empty() {
                        ui.label(RichText::new(t.skills_count.replace("{n}", &group.len().to_string()).replace("{on}", &on.to_string())).size(11.5).color(p.muted_fg));
                    }
                    if switch {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(12.0);
                            let mut on = tab.other_clis;
                            if toggle(ui, &mut on).on_hover_text(t.cli_skills_tip).changed() {
                                toggled_clis = Some(on);
                            }
                        });
                    }
                });
                if switch {
                    ui.add(egui::Label::new(RichText::new(t.cli_skills_help).small().color(p.muted_fg)).wrap());
                }
                ui.add_space(2.0);
                for skill in group {
                    if let Some(action) = skill_row(ui, t, skill) {
                        match action {
                            RowAction::Toggle(on) => toggled = Some((skill.name.clone(), on)),
                            RowAction::View => {
                                tab.viewing = Some(skill.clone());
                                tab.view_source = false;
                            }
                            RowAction::OpenFolder(dir) => platform::open(&dir.to_string_lossy()),
                            RowAction::Delete(dir) => tab.confirm_delete = Some((skill.name.clone(), dir)),
                        }
                    }
                }
            }
            ui.add_space(10.0);
            ui.label(RichText::new(t.add_hint.replace("{path}", &skills_dir.display().to_string())).small().color(p.muted_fg));
            ui.add_space(10.0);
        });

        if let Some((name, on)) = toggled {
            self.set_enabled(rt, state, &name, on);
        }
        if let Some(on) = toggled_clis {
            self.set_other_clis(ui.ctx(), rt, state, on);
        }
        if reload {
            self.installed.msg = None;
            self.reload_installed(ui.ctx(), rt, state);
        }
    }

    fn installed_dialogs(&mut self, ctx: &egui::Context, t: &SkillsTr, rt: &Runtime, state: &Arc<AppState>) {
        let tab = &mut self.installed;
        if let Some(skill) = tab.viewing.clone() {
            let mut close = false;
            let size = ctx.content_rect().size();
            let resp = egui::Modal::new(egui::Id::unique("skill-md-viewer")).frame(dialog_frame(&ctx.global_style())).show(ctx, |ui| {
                let (w, h) = ((size.x - 120.0).clamp(320.0, 760.0), (size.y - 160.0).max(240.0));
                ui.set_width(w);
                let p = style::palette(ui);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&skill.name).family(crate::style::sb()).size(16.0));
                    badge(ui, source_label(t, &skill.source), p.muted_fg);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::icon_button(ui, crate::icons::Icon::X, t.close).clicked() {
                            close = true;
                        }
                        if let Some(i) = style::segmented(ui, "skill-view", &[t.rendered, t.source_view], tab.view_source as usize) {
                            tab.view_source = i == 1;
                        }
                    });
                });
                if let Some(path) = &skill.path {
                    ui.add(egui::Label::new(RichText::new(path.display().to_string()).small().color(p.muted_fg)).selectable(true));
                }
                ui.separator();
                egui::ScrollArea::vertical().id_salt("skill-md-scroll").max_height(h).auto_shrink([false, true]).show(ui, |ui| {
                    if tab.view_source {
                        let mut text = skill.raw_markdown.as_str();
                        ui.add(egui::TextEdit::multiline(&mut text).code_editor().desired_width(f32::INFINITY));
                    } else {
                        let (front, body) = split_frontmatter(&skill.raw_markdown);
                        if let Some(front) = front {
                            egui::Frame::new().fill(p.secondary).corner_radius(8).inner_margin(8).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new(front).monospace().size(12.0));
                            });
                        }
                        CommonMarkViewer::new().show(ui, &mut tab.md_cache, &crate::md_links::drawable(body));
                    }
                });
            });
            if close || resp.should_close() {
                tab.viewing = None;
            }
        }

        if let Some((name, dir)) = tab.confirm_delete.clone() {
            let mut done = false;
            let resp = egui::Modal::new(egui::Id::unique("skill-delete")).frame(dialog_frame(&ctx.global_style())).show(ctx, |ui| {
                ui.set_max_width(420.0);
                let p = style::palette(ui);
                ui.label(RichText::new(t.delete_title.replace("{name}", &name)).family(crate::style::sb()).size(16.0));
                ui.add_space(4.0);
                ui.label(t.delete_body);
                code_block(ui, &dir.display().to_string(), 80.0);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if action_button(ui, t.delete, p.danger, Color32::WHITE).clicked() {
                        let folder = dir.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
                        tab.msg = Some(match skills_market::delete_skill(&self.ws, &[], &folder) {
                            Ok(_) => {
                                // A skill installed later under the same name should start enabled.
                                let _ = rt.block_on(async {
                                    let mut c = state.config.write().await;
                                    let before = c.agents.defaults.disabled_skills.len();
                                    c.agents.defaults.disabled_skills.retain(|s| !s.eq_ignore_ascii_case(&name));
                                    if c.agents.defaults.disabled_skills.len() != before {
                                        let _ = save_config(&c);
                                    }
                                });
                                (true, t.deleted.replace("{name}", &name))
                            }
                            Err((_, e)) => (false, format!("{}: {e}", t.error)),
                        });
                        self.gen.fetch_add(1, Ordering::Relaxed);
                        done = true;
                    }
                    if style::secondary_button(ui, None, t.cancel).clicked() {
                        done = true;
                    }
                });
            });
            if done || resp.should_close() {
                tab.confirm_delete = None;
            }
        }
    }
}

enum RowAction {
    Toggle(bool),
    View,
    OpenFolder(PathBuf),
    Delete(PathBuf),
}

/// What a skill is for, in the user's language. The description in the file is
/// written for the model: it lists the words that call for the skill.
fn shown_description(skill: &SkillInfo) -> &str {
    if skill.source != "builtin" {
        return &skill.description;
    }
    let (vi, en) = match skill.name.as_str() {
        "code-review" => ("Xem lại diff, commit, pull request hoặc file để tìm lỗi thật trước khi nhập vào dự án.", "Looks for real faults in a diff, a commit, a pull request or a file before it goes in."),
        "crew" => ("Cho nhiều công cụ lập trình AI (Claude Code, Codex, Aizen…) cùng làm một việc, mỗi bên một bản riêng, rồi xem lại chéo nhau.", "Several coding CLIs (Claude Code, Codex, Aizen …) work on one job side by side, each in its own copy, and review each other."),
        "cron" => ("Nhắc việc và chạy tác vụ theo giờ hẹn hoặc theo chu kỳ.", "Reminders and jobs at a set time or at intervals."),
        "data-analysis" => ("Làm việc với bảng Excel, CSV, PDF: tính tổng, lọc, so sánh, làm sạch, vẽ biểu đồ.", "Tables from Excel, CSV and PDF: totals, filters, comparisons, cleaning, charts."),
        "debugging" => ("Tìm nguyên nhân khi chương trình lỗi hoặc cho kết quả sai, rồi mới sửa.", "Finds the cause when something fails or gives a wrong result, before anything is changed."),
        "find-skills" => ("Tìm, cài, cập nhật và gỡ skill từ các kho công khai.", "Finds, installs, updates and removes skills from public registries."),
        "frontend-design" => ("Làm hoặc chỉnh trang web, màn hình ứng dụng, dashboard, slide cho đẹp và dễ dùng.", "Makes or restyles web pages, app screens, dashboards and slides."),
        "github" => ("Làm việc với GitHub: issue, pull request, CI, bản phát hành.", "Works with GitHub: issues, pull requests, CI runs, releases."),
        "image-generation" => ("Vẽ ảnh theo mô tả: minh hoạ, logo, poster.", "Draws pictures from a description: illustrations, logos, posters."),
        "memory" => ("Ghi nhớ, sửa hoặc quên thông tin qua các cuộc trò chuyện, và tìm lại điều đã nói.", "Remembers, changes or forgets facts across conversations, and finds what was said before."),
        "planning" => ("Chia một việc lớn hoặc chưa rõ thành các bước, viết kế hoạch để làm theo.", "Breaks a large or unclear job into steps and writes a plan to follow."),
        "puni-guide" => ("Trả lời câu hỏi về chính PUNI: làm được gì, cài đặt và file nằm ở đâu.", "Answers questions about PUNI itself: what it can do, where settings and files are."),
        "research" => ("Tìm hiểu từ nhiều nguồn, so sánh, kiểm tra thông tin mới.", "Researches several sources, compares, checks current facts."),
        "skill-creator" => ("Viết skill mới hoặc cải thiện skill đang có.", "Writes a new skill or improves one."),
        "summarize" => ("Tóm tắt trang web, bài viết, PDF, Word, đoạn chat hoặc video YouTube.", "Summarizes web pages, articles, PDF and Word files, chats and YouTube videos."),
        "theme" => ("Đổi màu, sáng tối, cỡ chữ, góc bo và ảnh nền của PUNI.", "Changes PUNI's colours, light or dark, text size, corners and wallpaper."),
        "weather" => ("Xem thời tiết hiện tại và những ngày tới.", "The weather now and in the next days."),
        "windows-admin" => ("Chăm sóc máy Windows: máy chậm, đầy ổ đĩa, cài gỡ phần mềm, mạng, máy in, báo lỗi.", "Looks after this Windows PC: slow, disk full, software, network, printers, error messages."),
        "writing-docs" => ("Viết hoặc sửa văn bản cho người khác đọc: hướng dẫn, báo cáo, thư, đề xuất, kể cả Word và PDF.", "Writes or reworks texts others will read: guides, reports, letters, proposals, also as Word or PDF."),
        _ => return &skill.description,
    };
    if punibot_core::island::ui_vi() { vi } else { en }
}

fn skill_row(ui: &mut egui::Ui, t: &SkillsTr, skill: &SkillInfo) -> Option<RowAction> {
    let p = style::palette(ui);
    let mut action = None;
    let dir = skill.path.as_deref().and_then(Path::parent).map(Path::to_path_buf);
    card(ui, |ui| {
        ui.horizontal(|ui| {
            let name = RichText::new(&skill.name).family(crate::style::sb()).size(15.0);
            ui.label(if skill.enabled { name } else { name.color(p.muted_fg) });
            badge(ui, source_label(t, &skill.source), p.muted_fg);
            let here = skill.runs_here();
            if !here {
                badge(ui, &t.for_system.replace("{os}", &systems(&skill.os)), p.muted_fg).on_hover_text(t.for_system_help);
            } else if skill.always {
                badge(ui, t.always_on, p.link).on_hover_text(t.always_help);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Nothing to switch where no chat is offered it.
                if here {
                    let mut on = skill.enabled;
                    if toggle(ui, &mut on).on_hover_text(t.enable_tip).changed() {
                        action = Some(RowAction::Toggle(on));
                    }
                    ui.add_space(6.0);
                }
                if let Some(dir) = &dir {
                    if skill.source == "workspace" && style::icon_button(ui, crate::icons::Icon::TRASH, t.delete).clicked() {
                        action = Some(RowAction::Delete(dir.clone()));
                    }
                    if style::icon_button(ui, crate::icons::Icon::FOLDER, t.open_folder).clicked() {
                        action = Some(RowAction::OpenFolder(dir.clone()));
                    }
                }
                if style::icon_button(ui, crate::icons::Icon::FILE_TEXT, t.view_md).clicked() {
                    action = Some(RowAction::View);
                }
            });
        });
        if !skill.description.is_empty() {
            ui.add(egui::Label::new(RichText::new(shown_description(skill)).color(p.muted_fg).size(13.0)).wrap());
        }
    });
    action
}

/// The frame of this page's dialogs.
pub(crate) fn dialog_frame(ui_style: &egui::Style) -> egui::Frame {
    style::dialog_frame(ui_style)
}

/// The systems a skill is for, as people write them: "macOS/Linux".
pub(crate) fn systems(os: &[String]) -> String {
    let mut names: Vec<String> = Vec::new();
    for o in os {
        let name = match o.to_lowercase().as_str() {
            "darwin" | "macos" | "mac" | "osx" => "macOS".to_string(),
            "linux" => "Linux".to_string(),
            _ => o.clone(),
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join("/")
}

fn source_label<'a>(t: &'a SkillsTr, source: &'a str) -> &'a str {
    match source {
        "workspace" => t.source_workspace,
        "plugin" => t.source_plugin,
        "cli" => t.source_cli,
        "builtin" => t.source_builtin,
        other => other,
    }
}

/// `(frontmatter, body)` of a SKILL.md.
fn split_frontmatter(md: &str) -> (Option<&str>, &str) {
    let md = md.trim_start_matches('\u{feff}');
    if let Some(rest) = md.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            let body = &rest[end + 4..];
            let body = body.split_once('\n').map(|(_, b)| b).unwrap_or("");
            return (Some(rest[..end].trim()), body);
        }
    }
    (None, md)
}

// ---------------------------------------------------------------------------
// Small widgets shared by the tabs

/// A row card: soft border, rounded, full width.
pub(crate) fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    style::card(ui, add)
}

/// A small coloured tag ("built-in", "always on", a category).
pub(crate) fn badge(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    style::badge(ui, text, color, color.gamma_multiply(0.14))
}

/// The main action of a dialog: the danger colour means a destructive one.
pub(crate) fn action_button(ui: &mut egui::Ui, text: &str, fill: Color32, _fg: Color32) -> egui::Response {
    if fill == style::palette(ui).danger {
        style::danger_button(ui, None, text)
    } else {
        style::primary_button(ui, None, text)
    }
}

/// A secondary button (Cancel and row actions).
pub(crate) fn small_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    style::secondary_button(ui, None, text)
}

/// An on/off switch.
pub(crate) fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    style::switch(ui, on)
}

/// `1234` → `1.2k`.
pub(crate) fn compact_number(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1_000.0).replace(".0k", "k"),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0).replace(".0M", "M"),
    }
}

/// A read-only monospace block (commands, command output).
pub(crate) fn code_block(ui: &mut egui::Ui, text: &str, max_height: f32) {
    let p = style::palette(ui);
    egui::Frame::new().fill(p.secondary).corner_radius(8).inner_margin(8).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical().id_salt(("code-block", text.len())).max_height(max_height).show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).monospace().size(12.5)).selectable(true).wrap());
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_split() {
        let (f, b) = split_frontmatter("---\nname: x\ndescription: y\n---\n\n# Body\n");
        assert_eq!(f, Some("name: x\ndescription: y"));
        assert_eq!(b, "\n# Body\n");
        assert_eq!(split_frontmatter("# Only body"), (None, "# Only body"));
    }

    #[test]
    fn systems_have_their_names() {
        let of = |os: &[&str]| systems(&os.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(of(&["darwin", "linux", "macOS"]), "macOS/Linux");
        assert_eq!(of(&["freebsd"]), "freebsd");
        for t in [&SkillsTr::VI, &SkillsTr::EN] {
            assert!(t.for_system.contains("{os}") && t.installed_other.contains("{os}") && t.installed_other.contains("{name}"));
            assert_eq!(source_label(t, "cli"), t.source_cli);
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(compact_number(999), "999");
        assert_eq!(compact_number(1000), "1k");
        assert_eq!(compact_number(12_345), "12.3k");
        assert_eq!(compact_number(2_000_000), "2M");
    }
}
