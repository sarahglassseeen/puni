//! Skills page → CLI apps: the CLI-Anything / extension catalogs, installed
//! apps, and install / update / uninstall / test.
//!
//! Install, update and uninstall run commands read from a remote registry,
//! so they first show the exact command and its source and run only after
//! the user confirms; the command is passed back as `confirmed_cmd`, and
//! the core refuses if the registry changed in between.

use eframe::egui::{self, Color32, RichText};
use punibot_core::cli_apps::{self, CliAppPlan};
use punibot_core::config::save_config;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use super::{action_button, badge, card, code_block, dialog_frame, small_button, toggle, SkillsGen, SkillsTr};
use crate::platform;
use crate::style;

const SHOWN_STEP: usize = 60;

#[derive(Clone, Debug, Default)]
struct CliApp {
    name: String,
    display_name: String,
    category: String,
    description: String,
    entry_point: String,
    entry_point_path: Option<String>,
    version: String,
    source: String,
    requires: String,
    brand_color: String,
    installed: bool,
    install_supported: bool,
}

impl CliApp {
    fn from_value(v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Self {
            name: s("name"),
            display_name: s("display_name"),
            category: s("category"),
            description: s("description"),
            entry_point: s("entry_point"),
            entry_point_path: v.get("entry_point_path").and_then(Value::as_str).map(str::to_string),
            version: s("version"),
            source: s("source"),
            requires: s("requires"),
            brand_color: s("brand_color"),
            installed: v.get("installed").and_then(Value::as_bool).unwrap_or(false),
            install_supported: v.get("install_supported").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}

struct LastAction {
    ok: bool,
    message: String,
    output: String,
}

/// What background tasks write and the UI reads.
#[derive(Default)]
struct Data {
    apps: Vec<CliApp>,
    loaded: bool,
    loading: bool,
    /// (action, app name) running now.
    busy: Option<(String, String)>,
    /// App whose command is being looked up for the confirmation.
    planning: Option<String>,
    /// (action, plan) waiting for the user's confirmation.
    confirm: Option<(String, CliAppPlan)>,
    last: Option<LastAction>,
}

#[derive(Default)]
pub struct CliTab {
    data: Arc<Mutex<Data>>,
    filter: String,
    category: String,
    installed_only: bool,
    shown: usize,
    /// `tools.cliApps.enable`, read when the page opens.
    enabled: Option<bool>,
}

fn source_name(source: &str) -> &str {
    match source {
        "harness" => "CLI-Anything",
        "public" => "CLI-Anything (public)",
        "extensions" => "nanobot-extension",
        other => other,
    }
}

impl CliTab {
    pub fn on_shown(&mut self) {
        self.enabled = None;
        let mut d = self.data.lock().unwrap();
        if !d.loading {
            d.loaded = false;
        }
    }

    fn load(&self, ctx: &egui::Context, rt: &Runtime, state: &Arc<AppState>, force: bool) {
        self.data.lock().unwrap().loading = true;
        let (st, data, ctx) = (state.clone(), self.data.clone(), ctx.clone());
        rt.spawn(async move {
            let ttl = st.config.read().await.tools.cli_apps.catalog_ttl_seconds;
            if force {
                cli_apps::refresh_catalog_if_needed(&st.http, ttl, true).await;
            }
            let payload = cli_apps::build_cli_apps_payload(&st.http, ttl, false).await;
            let apps = payload.get("apps").and_then(Value::as_array).map(|a| a.iter().map(CliApp::from_value).collect()).unwrap_or_default();
            let mut d = data.lock().unwrap();
            d.apps = apps;
            d.loading = false;
            d.loaded = true;
            ctx.request_repaint();
        });
    }

    /// Look up the command for `action`, then ask for confirmation.
    fn plan(&self, ctx: &egui::Context, rt: &Runtime, state: &Arc<AppState>, name: &str, action: &str) {
        self.data.lock().unwrap().planning = Some(name.to_string());
        let (st, data, ctx, name, action) = (state.clone(), self.data.clone(), ctx.clone(), name.to_string(), action.to_string());
        rt.spawn(async move {
            let ttl = st.config.read().await.tools.cli_apps.catalog_ttl_seconds;
            let res = cli_apps::plan_cli_app_action(&st.http, ttl, &name, &action).await;
            let mut d = data.lock().unwrap();
            d.planning = None;
            match res {
                Ok(plan) => d.confirm = Some((action, plan)),
                Err((_, e)) => d.last = Some(LastAction { ok: false, message: e, output: String::new() }),
            }
            ctx.request_repaint();
        });
    }

    /// Run `action` through `cli_apps::mutate_cli_app`. `confirmed` is the
    /// command the user saw (`None` for `test`, which needs no confirmation).
    #[allow(clippy::too_many_arguments)]
    fn run(&self, ctx: &egui::Context, t: &'static SkillsTr, rt: &Runtime, state: &Arc<AppState>, gen: &SkillsGen, name: &str, action: &str, confirmed: Option<String>) {
        self.data.lock().unwrap().busy = Some((action.to_string(), name.to_string()));
        let (st, data, ctx, gen, name, action) = (state.clone(), self.data.clone(), ctx.clone(), gen.clone(), name.to_string(), action.to_string());
        rt.spawn(async move {
            let cfg = st.config.read().await.clone();
            let ttl = cfg.tools.cli_apps.catalog_ttl_seconds;
            let ws = std::path::PathBuf::from(&cfg.agents.defaults.workspace);
            let mut params = json!({ "name": name });
            if let Some(cmd) = confirmed {
                params["confirmed_cmd"] = json!(cmd);
            }
            let res = cli_apps::mutate_cli_app(&st.http, ttl, &ws, &action, &params).await;
            let mut d = data.lock().unwrap();
            d.busy = None;
            d.last = Some(match res {
                Ok(payload) => {
                    if let Some(apps) = payload.get("apps").and_then(Value::as_array) {
                        d.apps = apps.iter().map(CliApp::from_value).collect();
                    }
                    let last = payload.get("last_action").cloned().unwrap_or_default();
                    let message = match action.as_str() {
                        "install" => t.done_install.replace("{name}", &name),
                        "update" => t.done_update.replace("{name}", &name),
                        "uninstall" => t.done_uninstall.replace("{name}", &name) + last.get("note").and_then(Value::as_str).unwrap_or(""),
                        _ => last.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                    };
                    LastAction {
                        ok: last.get("ok").and_then(Value::as_bool).unwrap_or(true),
                        message,
                        output: last.get("output").and_then(Value::as_str).unwrap_or("").to_string(),
                    }
                }
                Err((_, e)) => LastAction { ok: false, message: e, output: String::new() },
            });
            if action != "test" {
                // install/uninstall add or remove the `cli-<name>` skill.
                gen.fetch_add(1, Ordering::Relaxed);
            }
            ctx.request_repaint();
        });
    }

    fn set_enabled(&mut self, rt: &Runtime, state: &Arc<AppState>, on: bool) -> Result<(), String> {
        rt.block_on(async {
            let mut c = state.config.write().await;
            c.tools.cli_apps.enable = on;
            save_config(&c).map_err(|e| e.to_string())
        })?;
        self.enabled = Some(on);
        Ok(())
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &'static SkillsTr, rt: &Runtime, state: &Arc<AppState>, gen: &SkillsGen) {
        let p = style::palette(ui);
        let ctx = ui.ctx().clone();
        {
            let need = {
                let d = self.data.lock().unwrap();
                !d.loaded && !d.loading
            };
            if need {
                self.load(&ctx, rt, state, false);
            }
        }
        if self.enabled.is_none() {
            self.enabled = Some(rt.block_on(async { state.config.read().await.tools.cli_apps.enable }));
        }
        if self.shown == 0 {
            self.shown = SHOWN_STEP;
        }

        let (apps, loading, busy, planning) = {
            let d = self.data.lock().unwrap();
            (d.apps.clone(), d.loading, d.busy.clone(), d.planning.clone())
        };

        // Toolbar.
        let mut refresh = false;
        ui.horizontal(|ui| {
            if style::search_input(ui, "skills-cli-search", &mut self.filter, t.search_cli, 240.0).changed() {
                self.shown = SHOWN_STEP;
            }
            let mut cats: Vec<&str> = apps.iter().map(|a| a.category.as_str()).filter(|c| !c.is_empty()).collect();
            cats.sort_unstable();
            cats.dedup();
            let label = if self.category.is_empty() { t.all_categories.to_string() } else { self.category.clone() };
            crate::style::combo("cli-apps-category").selected_text(label).show_ui(ui, |ui| {
                crate::style::menu_value(ui, &mut self.category, String::new(), t.all_categories);
                for c in cats {
                    crate::style::menu_value(ui, &mut self.category, c.to_string(), c);
                }
            });
            crate::style::check(ui, &mut self.installed_only, t.installed_only);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let r = ui.add_enabled_ui(!loading, |ui| crate::style::pill_with(ui, Some(crate::icons::Icon::REFRESH), t.refresh_catalog, true, false)).inner;
                if r.clicked() {
                    refresh = true;
                }
                if loading {
                    crate::style::spinner(ui, 14.0);
                }
            });
        });
        if refresh {
            self.load(&ctx, rt, state, true);
        }

        // Agent switch and help lines.
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let mut on = self.enabled.unwrap_or(true);
            if toggle(ui, &mut on).changed() {
                if let Err(e) = self.set_enabled(rt, state, on) {
                    self.data.lock().unwrap().last = Some(LastAction { ok: false, message: e, output: String::new() });
                }
            }
            ui.label(RichText::new(t.cli_enable).size(13.0));
        });
        ui.label(RichText::new(t.cli_help).small().color(p.muted_fg));
        ui.horizontal(|ui| {
            crate::icons::show(ui, crate::icons::Icon::INFO, 16.0, p.muted_fg);
            ui.label(RichText::new(t.mcp_hint).small().color(p.muted_fg));
        });

        self.last_action(ui, t, &busy, planning.as_deref());

        let needle = self.filter.trim().to_lowercase();
        let matches = |a: &&CliApp| {
            (self.category.is_empty() || a.category == self.category)
                && (!self.installed_only || a.installed)
                && (needle.is_empty()
                    || a.name.contains(&needle)
                    || a.display_name.to_lowercase().contains(&needle)
                    || a.description.to_lowercase().contains(&needle))
        };
        let installed: Vec<&CliApp> = apps.iter().filter(|a| a.installed).filter(matches).collect();
        let catalog: Vec<&CliApp> = apps.iter().filter(|a| !a.installed).filter(matches).collect();
        let installed_total = apps.iter().filter(|a| a.installed).count();

        let mut clicked: Option<(String, String)> = None;
        let idle = busy.is_none() && planning.is_none();
        style::scroll_gutter(ui);
        egui::ScrollArea::vertical().id_salt("cli-apps").auto_shrink([false, false]).show(ui, |ui| {
            if apps.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new(if loading { t.loading } else { t.catalog_empty }).color(p.muted_fg));
                return;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(t.app_count.replace("{n}", &apps.len().to_string()).replace("{i}", &installed_total.to_string()))
                    .size(12.0)
                    .color(p.muted_fg),
            );
            if installed.is_empty() && catalog.is_empty() {
                ui.label(RichText::new(t.no_apps).color(p.muted_fg));
            }
            if !installed.is_empty() {
                section(ui, t.installed);
                for app in &installed {
                    if let Some(a) = app_row(ui, t, app, idle, &busy) {
                        clicked = Some((app.name.clone(), a.to_string()));
                    }
                }
            }
            if !catalog.is_empty() && !self.installed_only {
                section(ui, t.section_catalog);
                for app in catalog.iter().take(self.shown) {
                    if let Some(a) = app_row(ui, t, app, idle, &busy) {
                        clicked = Some((app.name.clone(), a.to_string()));
                    }
                }
                if catalog.len() > self.shown && ui.button(t.show_more.replace("{n}", &(catalog.len() - self.shown).to_string())).clicked() {
                    self.shown += SHOWN_STEP;
                }
            }
            ui.add_space(10.0);
        });

        if let Some((name, action)) = clicked {
            if action == "test" {
                self.run(&ctx, t, rt, state, gen, &name, "test", None);
            } else {
                self.plan(&ctx, rt, state, &name, &action);
            }
        }
        self.dialog(&ctx, t, rt, state, gen);
    }

    fn last_action(&self, ui: &mut egui::Ui, t: &SkillsTr, busy: &Option<(String, String)>, planning: Option<&str>) {
        let p = style::palette(ui);
        if let Some((action, name)) = busy {
            ui.horizontal(|ui| {
                crate::style::spinner(ui, 14.0);
                ui.label(RichText::new(format!("{} {action} {name}", t.working)).size(13.0));
            });
            return;
        }
        if planning.is_some() {
            ui.horizontal(|ui| {
                crate::style::spinner(ui, 14.0);
                ui.label(RichText::new(t.checking).size(13.0));
            });
            return;
        }
        let d = self.data.lock().unwrap();
        let Some(last) = &d.last else { return };
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(&last.message).size(13.0).color(if last.ok { p.ok } else { p.danger })).selectable(true).wrap());
        if !last.output.trim().is_empty() {
            crate::style::collapsing(RichText::new(t.output).size(12.5)).id_salt("cli-output").default_open(!last.ok).show(ui, |ui| {
                code_block(ui, &last.output, 180.0);
            });
        }
    }

    fn dialog(&mut self, ctx: &egui::Context, t: &'static SkillsTr, rt: &Runtime, state: &Arc<AppState>, gen: &SkillsGen) {
        let Some((action, plan)) = self.data.lock().unwrap().confirm.clone() else { return };
        let mut done = false;
        let mut go = false;
        let resp = egui::Modal::new(egui::Id::unique("cli-app-confirm")).frame(dialog_frame(&ctx.global_style())).show(ctx, |ui| {
            ui.set_max_width(560.0);
            let p = style::palette(ui);
            let title = match action.as_str() {
                "update" => t.confirm_update,
                "uninstall" => t.confirm_uninstall,
                _ => t.confirm_install,
            };
            ui.label(RichText::new(title.replace("{name}", &plan.display_name)).family(crate::style::sb()).size(16.0));
            ui.add_space(6.0);
            match &plan.command {
                Some(cmd) => {
                    ui.label(t.cmd_intro);
                    code_block(ui, cmd, 120.0);
                    if action == "uninstall" {
                        ui.label(RichText::new(t.uninstall_note.replace("{name}", &plan.name)).small().color(p.muted_fg));
                    }
                }
                None if action == "uninstall" => {
                    ui.label(t.no_cmd_uninstall.replace("{name}", &plan.name));
                }
                None => {
                    ui.label(t.no_cmd_install);
                }
            }
            ui.add_space(6.0);
            ui.label(RichText::new(t.cmd_from.replace("{source}", source_name(&plan.source))).small().color(p.muted_fg));
            if !plan.registry_url.is_empty() && ui.link(RichText::new(&plan.registry_url).small()).clicked() {
                platform::open_url(&plan.registry_url);
            }
            if !plan.homepage.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}:", t.homepage)).small().color(p.muted_fg));
                    if ui.link(RichText::new(&plan.homepage).small()).clicked() {
                        platform::open_url(&plan.homepage);
                    }
                });
            }
            if !plan.requires.is_empty() {
                ui.label(RichText::new(t.requires.replace("{x}", &plan.requires)).small().color(p.muted_fg));
            }
            if plan.command.is_some() && action != "uninstall" {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    crate::icons::show(ui, crate::icons::Icon::ALERT, 16.0, p.warn);
                    ui.add(egui::Label::new(RichText::new(t.cmd_warning).small().color(p.warn)).wrap());
                });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let label = if plan.command.is_some() { t.run_cmd } else { t.continue_ };
                let (fill, fg) = if action == "uninstall" { (p.danger, Color32::WHITE) } else { (p.primary, p.primary_fg) };
                if action_button(ui, label, fill, fg).clicked() {
                    go = true;
                    done = true;
                }
                if small_button(ui, t.cancel).clicked() {
                    done = true;
                }
            });
        });
        if done || resp.should_close() {
            self.data.lock().unwrap().confirm = None;
        }
        if go {
            self.run(ctx, t, rt, state, gen, &plan.name, &action, Some(plan.command.clone().unwrap_or_default()));
        }
    }
}

fn section(ui: &mut egui::Ui, label: &str) {
    let p = style::palette(ui);
    ui.add_space(8.0);
    ui.label(RichText::new(label).size(11.5).family(crate::style::sb()).color(p.muted_fg));
    ui.add_space(2.0);
}

/// Draws one app; returns the action clicked (`install`, `update`,
/// `uninstall`, `test`).
fn app_row(ui: &mut egui::Ui, t: &SkillsTr, app: &CliApp, idle: bool, busy: &Option<(String, String)>) -> Option<&'static str> {
    let p = style::palette(ui);
    let mut action = None;
    card(ui, |ui| {
        ui.horizontal(|ui| {
            let c = Color32::from_hex(&app.brand_color).unwrap_or(p.muted_fg);
            let c = if ui.visuals().dark_mode && c.r() < 60 && c.g() < 60 && c.b() < 60 { p.muted_fg } else { c };
            style::dot(ui, c);
            ui.label(RichText::new(if app.display_name.is_empty() { &app.name } else { &app.display_name }).family(crate::style::sb()).size(15.0));
            if !app.category.is_empty() {
                badge(ui, &app.category, p.muted_fg);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if busy.as_ref().is_some_and(|(_, n)| *n == app.name) {
                    crate::style::spinner(ui, 14.0);
                } else if app.installed {
                    if ui.add_enabled(idle, egui::Button::new(RichText::new(t.uninstall).size(12.5).color(p.danger))).clicked() {
                        action = Some("uninstall");
                    }
                    if app.install_supported && ui.add_enabled(idle, egui::Button::new(RichText::new(t.update).size(12.5))).clicked() {
                        action = Some("update");
                    }
                    if ui.add_enabled(idle, egui::Button::new(RichText::new(t.test).size(12.5))).clicked() {
                        action = Some("test");
                    }
                    crate::icons::show(ui, crate::icons::Icon::CHECK, 16.0, p.ok);
                    ui.label(RichText::new(t.installed).color(p.ok).size(13.0));
                } else if app.install_supported {
                    if ui.add_enabled(idle, egui::Button::new(RichText::new(t.install).family(crate::style::sb())).min_size(egui::vec2(0.0, 26.0))).clicked() {
                        action = Some("install");
                    }
                } else {
                    ui.label(RichText::new(t.no_install_cmd).size(12.5).color(p.muted_fg));
                }
            });
        });
        if !app.description.is_empty() {
            crate::fonts::ensure_for(ui.ctx(), &app.description);
            ui.add(egui::Label::new(RichText::new(&app.description).size(13.0).color(p.muted_fg)).wrap());
        }
        let mut meta = vec![source_name(&app.source).to_string()];
        if !app.version.is_empty() && app.version != "latest" {
            meta.push(format!("v{}", app.version.trim_start_matches('v')));
        }
        if !app.requires.is_empty() {
            meta.push(t.requires.replace("{x}", &app.requires));
        }
        ui.add(egui::Label::new(RichText::new(meta.join("  ·  ")).size(12.0).color(p.muted_fg)).wrap());
        if app.installed {
            let path = app.entry_point_path.clone().unwrap_or_else(|| t.not_on_path.to_string());
            ui.add(egui::Label::new(RichText::new(t.entry.replace("{x}", &format!("{}  ({path})", app.entry_point))).monospace().size(12.0)).selectable(true).wrap());
        }
    });
    action
}
