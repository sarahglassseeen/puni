//! Settings → MCP (servers, presets, custom servers, import, sign-in) and
//! Settings → Plugins (Agent Plugins in `<workspace>/plugins`).
//!
//! Changes here are saved and applied at once (like the old WebUI), not by
//! the window's Save button.

use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextFormat};
use punibot_core::config::{save_config, Config};
use punibot_core::mcp::{self, McpPresetDef, ServerStatus, ServerView, SignIn};
use punibot_core::plugins::{self, AgentPlugin};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Tr;
use crate::platform;
use crate::style;

const KINDS: [(&str, &str); 3] = [("stdio", "stdio"), ("streamableHttp", "Streamable HTTP"), ("sse", "SSE")];
const PRESETS_SHOWN: usize = 40;

#[derive(Default)]
struct CustomForm {
    name: String,
    kind: usize,
    command: String,
    args: String,
    env: String,
    url: String,
    headers: String,
}

#[derive(Default)]
struct ServerEdit {
    timeout: u64,
    tools: String,
    use_proxy: bool,
    json: String,
    fields: HashMap<String, String>,
}

pub struct McpPage {
    presets: Vec<McpPresetDef>,
    view: Vec<ServerView>,
    view_at: Option<Instant>,
    edits: HashMap<String, ServerEdit>,
    filter: String,
    category: String,
    picked: Option<String>,
    values: HashMap<String, String>,
    custom: CustomForm,
    import: String,
    /// Result line of the last action (may be written by background tasks).
    msg: Arc<Mutex<Option<String>>>,
    plugins: Option<Vec<AgentPlugin>>,
}

impl Default for McpPage {
    fn default() -> Self {
        Self {
            presets: mcp::load_preset_defs(),
            view: Vec::new(),
            view_at: None,
            edits: HashMap::new(),
            filter: String::new(),
            category: String::new(),
            picked: None,
            values: HashMap::new(),
            custom: CustomForm::default(),
            import: String::new(),
            msg: Arc::new(Mutex::new(None)),
            plugins: None,
        }
    }
}

fn lines(s: &str) -> impl Iterator<Item = &str> {
    s.lines().map(str::trim).filter(|l| !l.is_empty())
}

fn status_text<'a>(t: &'a Tr, s: &ServerStatus) -> &'a str {
    match s {
        ServerStatus::Connected => t.status_connected,
        ServerStatus::Connecting => t.status_connecting,
        ServerStatus::Failed => t.status_failed,
        ServerStatus::AuthorizationRequired => t.status_auth,
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

impl McpPage {
    fn set_msg(&self, m: impl Into<String>) {
        *self.msg.lock().unwrap() = Some(m.into());
    }

    fn refresh(&mut self, state: &Arc<AppState>) {
        if self.view_at.is_none_or(|t| t.elapsed() > Duration::from_millis(700)) {
            // Never block the UI thread; keep the last view if the list is busy.
            if let Some(v) = state.mcp.try_snapshot() {
                self.view = v;
                self.view_at = Some(Instant::now());
            }
        }
    }

    fn resync(&mut self, rt: &Runtime, state: &Arc<AppState>) {
        let st = state.clone();
        rt.spawn(async move {
            let cfg = st.config.read().await.clone();
            st.mcp.sync_from_config(&st.http, &cfg).await;
        });
        self.view_at = None;
    }

    /// Change `tools.mcpServers` in the live config, save it, reconnect.
    fn update_servers(
        &mut self,
        rt: &Runtime,
        state: &Arc<AppState>,
        cfg: &mut Config,
        f: impl FnOnce(&mut BTreeMap<String, Value>),
    ) -> bool {
        let res = rt.block_on(async {
            let mut c = state.config.write().await;
            f(&mut c.tools.mcp_servers);
            save_config(&c).map(|_| c.tools.mcp_servers.clone()).map_err(|e| e.to_string())
        });
        match res {
            Ok(servers) => {
                cfg.tools.mcp_servers = servers;
                self.resync(rt, state);
                true
            }
            Err(e) => {
                self.set_msg(e);
                false
            }
        }
    }

    pub fn servers(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        self.refresh(state);
        let connecting = self.view.iter().any(|v| v.status == ServerStatus::Connecting);
        ui.ctx().request_repaint_after(if connecting { Duration::from_millis(800) } else { Duration::from_secs(4) });
        let p = style::palette(ui);

        let connected = self.view.iter().filter(|v| v.status == ServerStatus::Connected).count();
        let tools: usize = self.view.iter().map(|v| v.tools.len()).sum();
        let summary = t.mcp_summary.replace("{connected}", &connected.to_string()).replace("{total}", &self.view.len().to_string()).replace("{tools}", &tools.to_string());
        let mut names: Vec<String> = cfg.tools.mcp_servers.keys().cloned().collect();
        for v in &self.view {
            if !names.contains(&v.name) {
                names.push(v.name.clone());
            }
        }
        names.sort();
        let mut reload = false;
        let msg = self.msg.lock().unwrap().clone();
        style::section(
            ui,
            t.mcp_servers,
            Some(names.len()),
            Some(&summary),
            |ui| {
                reload = style::row_action(ui, crate::icons::Icon::REFRESH, t.reload, false).clicked();
            },
            |ui| {
                if let Some(m) = msg {
                    ui.add(egui::Label::new(RichText::new(m).small()).selectable(true));
                }
                if names.is_empty() {
                    style::empty_state(ui, crate::icons::Icon::PLUG, t.no_servers);
                }
                for (i, name) in names.iter().enumerate() {
                    if i > 0 {
                        style::row_rule(ui);
                    }
                    self.server_row(ui, t, rt, state, cfg, name, p);
                }
            },
        );
        if reload {
            self.resync(rt, state);
        }

        style::section(ui, t.add_server, None, None, |_| {}, |ui| {
            self.presets_list(ui, t, rt, state, cfg);
            ui.add_space(10.0);
            style::row_rule(ui);
            crate::style::collapsing(t.custom_server).id_salt("mcp-custom").show(ui, |ui| self.custom_form(ui, t, rt, state, cfg));
            crate::style::collapsing(t.import_json).id_salt("mcp-import").show(ui, |ui| self.import_form(ui, t, rt, state, cfg));
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn server_row(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, name: &str, p: &style::Palette) {
        let view = self.view.iter().find(|v| v.name == name).cloned();
        let srv = cfg.tools.mcp_servers.get(name).cloned();
        let disabled = srv.as_ref().is_some_and(mcp::is_disabled);
        let (status, color) = if disabled {
            (t.status_disabled.to_string(), p.muted_fg)
        } else {
            match &view {
                Some(v) => (
                    status_text(t, &v.status).to_string(),
                    match v.status {
                        ServerStatus::Connected => p.ok,
                        ServerStatus::Connecting => p.muted_fg,
                        ServerStatus::AuthorizationRequired => p.warn,
                        ServerStatus::Failed => p.danger,
                    },
                ),
                None => (t.status_connecting.to_string(), p.muted_fg),
            }
        };
        let transport = view.as_ref().map(|v| v.transport.clone()).unwrap_or_else(|| srv.as_ref().map(|s| mcp::transport_of(s).as_str().to_string()).unwrap_or_default());
        let mut job = LayoutJob::default();
        let fmt = |c: Color32| TextFormat { color: c, font_id: FontId::proportional(14.0), ..Default::default() };
        job.append(name, 0.0, fmt(p.fg));
        // The state in words, coloured by itself: no dot in front of the name.
        let small = |c: Color32| TextFormat { color: c, font_id: FontId::proportional(12.5), valign: egui::Align::Center, ..Default::default() };
        job.append(&format!("   {status}"), 0.0, small(color));
        let mut tail = format!(" · {transport}");
        if let Some(v) = view.as_ref().filter(|v| !v.tools.is_empty()) {
            tail.push_str(&format!(" · {}", t.tools_count.replace("{n}", &v.tools.len().to_string())));
        }
        job.append(&tail, 0.0, small(p.muted_fg));

        crate::style::collapsing(job).id_salt(("mcp-srv", name)).show(ui, |ui| {
            if let Some(plugin) = view.as_ref().and_then(|v| v.plugin.clone()) {
                ui.label(RichText::new(t.from_plugin.replace("{name}", &plugin)).small().weak());
            }
            if let Some(v) = &view {
                if !v.server_info.is_empty() {
                    ui.label(RichText::new(&v.server_info).small().weak());
                }
                if v.status == ServerStatus::AuthorizationRequired {
                    ui.label(RichText::new(t.mcp_sign_in_hint).small().color(p.warn));
                } else if let Some(err) = &v.error {
                    ui.add(egui::Label::new(RichText::new(err).small().color(p.danger)).selectable(true));
                }
            }
            ui.horizontal_wrapped(|ui| {
                if !disabled && ui.button(t.reconnect).clicked() {
                    let mcp = state.mcp.clone();
                    let n = name.to_string();
                    rt.spawn(async move { mcp.reconnect(&n).await });
                    self.view_at = None;
                }
                if let Some(v) = view.as_ref().filter(|v| v.can_sign_in && !disabled) {
                    if v.signed_in {
                        if ui.button(t.sign_out).clicked() {
                            let mcp = state.mcp.clone();
                            let n = name.to_string();
                            rt.spawn(async move { mcp.sign_out(&n).await });
                            self.view_at = None;
                        }
                    } else if ui.button(RichText::new(t.sign_in).family(crate::style::sb())).clicked() {
                        let mcp = state.mcp.clone();
                        let n = name.to_string();
                        let ctx = ui.ctx().clone();
                        rt.spawn(async move {
                            let _ = mcp.sign_in(&n, platform::open).await;
                            ctx.request_repaint();
                        });
                    }
                }
                if srv.is_some() {
                    let label = if disabled { t.enable } else { t.disable };
                    if ui.button(label).clicked() {
                        let n = name.to_string();
                        self.update_servers(rt, state, cfg, |m| {
                            if let Some(obj) = m.get_mut(&n).and_then(Value::as_object_mut) {
                                obj.remove("enabled");
                                if disabled {
                                    obj.remove("disabled");
                                } else {
                                    obj.insert("disabled".into(), json!(true));
                                }
                            }
                        });
                    }
                    if ui.button(t.remove).clicked() {
                        let n = name.to_string();
                        if self.update_servers(rt, state, cfg, |m| {
                            m.remove(&n);
                        }) {
                            punibot_core::mcp_oauth::logout(name);
                            self.edits.remove(name);
                        }
                    }
                }
            });
            if let Some(s) = state.mcp.sign_in_state(name) {
                let line = match s {
                    SignIn::Pending => t.signing_in.to_string(),
                    SignIn::Done => t.signed_in.to_string(),
                    SignIn::Failed(e) => format!("{}: {e}", t.error),
                };
                ui.add(egui::Label::new(RichText::new(line).small()).selectable(true));
            }
            if let Some(srv) = &srv {
                self.server_settings(ui, t, rt, state, cfg, name, srv);
            }
            if let Some(v) = view.as_ref().filter(|v| !v.tools.is_empty()) {
                crate::style::collapsing(format!("{} ({})", t.tools, v.tools.len())).id_salt(("mcp-tools", name)).show(ui, |ui| {
                    for (tool, desc) in &v.tools {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(tool).monospace().size(12.0));
                            ui.label(RichText::new(first_line(desc)).small().weak());
                        });
                    }
                });
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn server_settings(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, name: &str, srv: &Value) {
        let preset = self.presets.iter().find(|p| p.name == name).cloned();
        let edit = self.edits.entry(name.to_string()).or_insert_with(|| ServerEdit {
            timeout: mcp::tool_timeout(srv),
            tools: mcp::enabled_tools(srv).join(", "),
            use_proxy: srv.get("useProxy").and_then(Value::as_bool).unwrap_or(false),
            json: serde_json::to_string_pretty(srv).unwrap_or_default(),
            fields: preset
                .iter()
                .flat_map(|p| p.fields.iter())
                .map(|f| (f.name.clone(), mcp::extract_field_value(srv, f).unwrap_or_default()))
                .collect(),
        });
        let remote = mcp::transport_of(srv) != mcp::Transport::Stdio;
        let mut apply = false;
        crate::style::collapsing(t.advanced).id_salt(("mcp-set", name)).show(ui, |ui| {
            egui::Grid::new(("mcp-grid", name)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for f in preset.iter().flat_map(|p| p.fields.iter()) {
                    ui.label(&f.label);
                    let v = edit.fields.entry(f.name.clone()).or_default();
                    ui.add(crate::style::line_edit(v).password(f.secret).hint_text(&f.placeholder).desired_width(crate::style::fit(ui, 300.0)));
                    ui.end_row();
                }
                ui.label(t.tool_timeout);
                ui.add(egui::DragValue::new(&mut edit.timeout).range(1..=3600));
                ui.end_row();
                ui.label(t.enabled_tools);
                ui.add(crate::style::line_edit(&mut edit.tools).hint_text("*").desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
                if remote {
                    ui.label("");
                    crate::style::check(ui, &mut edit.use_proxy, t.use_proxy);
                    ui.end_row();
                }
            });
            ui.label(RichText::new(t.enabled_tools_help).small().weak());
            if ui.button(t.apply).clicked() {
                apply = true;
            }
        });
        let mut apply_json = false;
        crate::style::collapsing(t.edit_json).id_salt(("mcp-json", name)).show(ui, |ui| {
            ui.add(egui::TextEdit::multiline(&mut edit.json).code_editor().desired_rows(6).desired_width(f32::INFINITY));
            if ui.button(t.apply).clicked() {
                apply_json = true;
            }
        });
        if apply {
            let mut next = srv.clone();
            if let Some(p) = &preset {
                for f in &p.fields {
                    if let Some(v) = edit.fields.get(&f.name).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        mcp::apply_field_to_server(&mut next, f, v);
                    }
                }
            }
            let tools: Vec<String> = edit.tools.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
            if let Some(obj) = next.as_object_mut() {
                obj.remove("tool_timeout");
                obj.remove("enabled_tools");
                obj.insert("toolTimeout".into(), json!(edit.timeout));
                obj.insert("enabledTools".into(), json!(if tools.is_empty() { vec!["*".to_string()] } else { tools }));
                if remote {
                    obj.insert("useProxy".into(), json!(edit.use_proxy));
                }
            }
            let n = name.to_string();
            if self.update_servers(rt, state, cfg, |m| {
                m.insert(n, next);
            }) {
                self.edits.remove(name);
                self.set_msg(t.saved);
            }
        } else if apply_json {
            match serde_json::from_str::<Value>(&edit.json) {
                Ok(v) if v.is_object() => {
                    let n = name.to_string();
                    if self.update_servers(rt, state, cfg, |m| {
                        m.insert(n, v);
                    }) {
                        self.edits.remove(name);
                        self.set_msg(t.saved);
                    }
                }
                Ok(_) => self.set_msg(format!("{}: JSON object expected", t.error)),
                Err(e) => self.set_msg(format!("{}: {e}", t.error)),
            }
        }
    }

    fn presets_list(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        let total = self.presets.iter().filter(|p| p.install_supported).count();
        ui.horizontal(|ui| {
            style::search_input(ui, "mcp-presets-search", &mut self.filter, &t.search_presets.replace("{n}", &total.to_string()), 300.0);
            let mut cats: Vec<&str> = self.presets.iter().map(|p| p.category.as_str()).collect();
            cats.sort();
            cats.dedup();
            let label = if self.category.is_empty() { t.all_categories.to_string() } else { self.category.clone() };
            crate::style::combo("mcp-cat").selected_text(label).show_ui(ui, |ui| {
                crate::style::menu_value(ui, &mut self.category, String::new(), t.all_categories);
                for c in cats {
                    crate::style::menu_value(ui, &mut self.category, c.to_string(), c);
                }
            });
        });
        let needle = self.filter.trim().to_lowercase();
        let matching: Vec<McpPresetDef> = self
            .presets
            .iter()
            .filter(|p| p.install_supported)
            .filter(|p| self.category.is_empty() || p.category == self.category)
            .filter(|p| needle.is_empty() || p.name.contains(&needle) || p.display_name.to_lowercase().contains(&needle) || p.description.to_lowercase().contains(&needle))
            .cloned()
            .collect();
        let shown = if needle.is_empty() && self.category.is_empty() { PRESETS_SHOWN } else { usize::MAX };
        let p = style::palette(ui);
        ui.add_space(8.0);
        for (i, preset) in matching.iter().take(shown).enumerate() {
            let added = cfg.tools.mcp_servers.contains_key(&preset.name);
            if i > 0 {
                style::row_rule(ui);
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                // A tile in the server's brand colour with its initial.
                let c = Color32::from_hex(&preset.brand_color).unwrap_or(p.muted_fg);
                // Near-black brands would vanish on the dark theme's tile.
                let c = if ui.visuals().dark_mode && (c.r() as u32 + c.g() as u32 + c.b() as u32) < 150 { p.body } else { c };
                let (tile, _) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
                ui.painter().rect_filled(tile, 8.0, p.secondary);
                ui.painter().rect_filled(egui::Rect::from_center_size(tile.center(), egui::vec2(10.0, 10.0)), 3.0, c);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if added {
                        style::badge(ui, t.configured, p.ok, p.ok.gamma_multiply(0.12));
                    } else if style::row_action(ui, crate::icons::Icon::PLUS, t.add, false).clicked() {
                        if preset.fields.is_empty() {
                            let srv = mcp::preset_server(preset, &HashMap::new());
                            let n = preset.name.clone();
                            self.update_servers(rt, state, cfg, |m| {
                                m.insert(n, srv);
                            });
                        } else {
                            self.picked = Some(preset.name.clone());
                            self.values.clear();
                        }
                    }
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(RichText::new(&preset.display_name).family(crate::style::sb()).color(p.fg));
                            ui.label(RichText::new(&preset.category).size(12.0).color(p.muted_fg));
                        });
                        ui.add(egui::Label::new(RichText::new(&preset.description).size(12.5).color(p.muted_fg)).truncate());
                    });
                });
            });
            if self.picked.as_deref() == Some(preset.name.as_str()) {
                ui.add_space(6.0);
                self.preset_form(ui, t, rt, state, cfg, preset);
            }
        }
        if matching.len() > shown {
            ui.label(RichText::new(t.more_presets.replace("{n}", &(matching.len() - shown).to_string())).small().weak());
        }
    }

    fn preset_form(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, preset: &McpPresetDef) {
        crate::style::card(ui, |ui| {
            egui::Grid::new(("preset-form", &preset.name)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for f in &preset.fields {
                    ui.label(if f.required { format!("{} *", f.label) } else { f.label.clone() });
                    let v = self.values.entry(f.name.clone()).or_default();
                    ui.add(crate::style::line_edit(v).password(f.secret).hint_text(&f.placeholder).desired_width(crate::style::fit(ui, 300.0)));
                    ui.end_row();
                }
            });
            if !preset.requires.is_empty() {
                ui.label(RichText::new(t.requires.replace("{x}", &preset.requires)).small().weak());
            }
            if !preset.note.is_empty() {
                ui.label(RichText::new(&preset.note).small().weak());
            }
            let ready = preset.fields.iter().all(|f| !f.required || self.values.get(&f.name).is_some_and(|v| !v.trim().is_empty()));
            ui.horizontal(|ui| {
                if ui.add_enabled(ready, egui::Button::new(RichText::new(t.add).family(crate::style::sb()))).clicked() {
                    let srv = mcp::preset_server(preset, &self.values);
                    let n = preset.name.clone();
                    if self.update_servers(rt, state, cfg, |m| {
                        m.insert(n, srv);
                    }) {
                        self.picked = None;
                        self.values.clear();
                    }
                }
                if crate::style::secondary_button(ui, None, t.cancel).clicked() {
                    self.picked = None;
                }
                if !preset.docs_url.is_empty() && ui.link(t.docs).clicked() {
                    platform::open(&preset.docs_url);
                }
            });
        });
    }

    fn custom_form(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        let f = &mut self.custom;
        egui::Grid::new("mcp-custom-grid").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label(t.server_name);
            ui.add(crate::style::line_edit(&mut f.name).hint_text("my-server").desired_width(crate::style::fit(ui, 300.0)));
            ui.end_row();
            ui.label(t.transport);
            crate::style::combo("mcp-kind").selected_text(KINDS[f.kind].1).show_ui(ui, |ui| {
                for (i, (_, label)) in KINDS.iter().enumerate() {
                    crate::style::menu_value(ui, &mut f.kind, i, *label);
                }
            });
            ui.end_row();
            if f.kind == 0 {
                ui.label(t.command);
                ui.add(crate::style::line_edit(&mut f.command).hint_text("npx").desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
                ui.label(t.args_hint);
                ui.add(egui::TextEdit::multiline(&mut f.args).hint_text("-y\n@modelcontextprotocol/server-filesystem\nC:\\Users").desired_rows(3).desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
                ui.label(t.env_hint);
                ui.add(egui::TextEdit::multiline(&mut f.env).hint_text("API_KEY=…").desired_rows(2).desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
            } else {
                ui.label("URL");
                ui.add(crate::style::line_edit(&mut f.url).hint_text("https://example.com/mcp").desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
                ui.label(t.headers_hint);
                ui.add(egui::TextEdit::multiline(&mut f.headers).hint_text("Authorization: Bearer …").desired_rows(2).desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
            }
        });
        let name = f.name.trim().to_string();
        let taken = cfg.tools.mcp_servers.contains_key(&name);
        let ready = !name.is_empty() && !taken && if f.kind == 0 { !f.command.trim().is_empty() } else { !f.url.trim().is_empty() };
        if taken {
            ui.label(RichText::new(t.name_taken).small().weak());
        }
        if ui.add_enabled(ready, egui::Button::new(t.add)).clicked() {
            let mut srv = json!({ "type": KINDS[f.kind].0, "toolTimeout": 30 });
            if f.kind == 0 {
                srv["command"] = json!(f.command.trim());
                srv["args"] = json!(lines(&f.args).collect::<Vec<_>>());
                let env: serde_json::Map<String, Value> = lines(&f.env).filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_string(), json!(v.trim()))).collect();
                if !env.is_empty() {
                    srv["env"] = Value::Object(env);
                }
            } else {
                srv["url"] = json!(f.url.trim());
                let headers: serde_json::Map<String, Value> = lines(&f.headers).filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), json!(v.trim()))).collect();
                if !headers.is_empty() {
                    srv["headers"] = Value::Object(headers);
                }
            }
            if self.update_servers(rt, state, cfg, |m| {
                m.insert(name, srv);
            }) {
                self.custom = CustomForm::default();
            }
        }
    }

    fn import_form(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        ui.add(egui::TextEdit::multiline(&mut self.import).code_editor().hint_text(t.import_hint).desired_rows(5).desired_width(f32::INFINITY));
        let mut text: Option<String> = None;
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.import.trim().is_empty(), egui::Button::new(t.import_json)).clicked() {
                text = Some(self.import.clone());
            }
            if ui.button(t.import_cursor).clicked() {
                match mcp::cursor_config() {
                    Some(c) => text = Some(c),
                    None => self.set_msg(format!("{}: ~/.cursor/mcp.json", t.error)),
                }
            }
        });
        if let Some(text) = text {
            match mcp::parse_import(&text) {
                Ok(found) => {
                    let n = found.len();
                    if self.update_servers(rt, state, cfg, |m| m.extend(found)) {
                        self.import.clear();
                        self.set_msg(t.imported.replace("{n}", &n.to_string()));
                    }
                }
                Err(e) => self.set_msg(format!("{}: {e}", t.error)),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Plugins

    pub fn plugins(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &Config) {
        let ws = PathBuf::from(&cfg.agents.defaults.workspace);
        let dir = ws.join("plugins");
        if self.plugins.is_none() {
            self.plugins = Some(plugins::discover(&ws));
        }
        ui.add(egui::Label::new(RichText::new(t.plugins_help.replace("{path}", &dir.display().to_string())).size(12.5).color(style::palette(ui).muted_fg)).wrap());
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if style::row_action(ui, crate::icons::Icon::FOLDER_OPEN, t.open_folder, false).clicked() {
                let _ = std::fs::create_dir_all(&dir);
                platform::open(&dir.to_string_lossy());
            }
            if style::row_action(ui, crate::icons::Icon::REFRESH, t.reload, false).clicked() {
                self.plugins = None;
            }
        });
        ui.add_space(8.0);
        if let Some(m) = self.msg.lock().unwrap().clone() {
            ui.add(egui::Label::new(RichText::new(m).small()).selectable(true));
        }
        ui.add_space(6.0);
        let list = self.plugins.clone().unwrap_or_default();
        if list.is_empty() {
            style::empty_state(ui, crate::icons::Icon::PACKAGE, t.no_plugins);
        }
        let p = style::palette(ui);
        let mut changed = false;
        for plugin in list {
            crate::style::card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let c = plugin.accent_color.as_deref().and_then(|h| Color32::from_hex(h).ok()).unwrap_or(p.muted_fg);
                    style::dot(ui, c);
                    ui.label(RichText::new(&plugin.display_name).family(crate::style::sb()));
                    ui.label(RichText::new(&plugin.category).small().weak());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let mut on = plugin.enabled;
                        if crate::style::check(ui, &mut on, t.enable).changed() {
                            match plugins::set_enabled(&ws, &plugin.name, on) {
                                Ok(()) => changed = true,
                                Err(e) => self.set_msg(format!("{}: {e}", t.error)),
                            }
                        }
                    });
                });
                if !plugin.description.is_empty() {
                    ui.label(&plugin.description);
                }
                let mut parts = Vec::new();
                if !plugin.mcp_servers.is_empty() {
                    parts.push(format!("MCP: {}", plugin.mcp_servers.join(", ")));
                }
                if !plugin.skills.is_empty() {
                    parts.push(format!("{}: {}", t.skills, plugin.skills.join(", ")));
                }
                if !plugin.permissions.is_empty() {
                    parts.push(format!("{}: {}", t.permissions, plugin.permissions.join(", ")));
                }
                if !parts.is_empty() {
                    ui.label(RichText::new(parts.join("  ·  ")).small().weak());
                }
                if !plugin.repository.is_empty() && ui.link(RichText::new(&plugin.repository).small()).clicked() {
                    platform::open(&plugin.repository);
                }
            });
            ui.add_space(4.0);
        }
        if changed {
            self.plugins = None;
            self.resync(rt, state);
        }
    }
}
