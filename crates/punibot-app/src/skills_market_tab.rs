//! Skills page → Marketplace: trending skills and search on skills.sh and
//! SkillHub, with install into `<workspace>/skills`.

use eframe::egui::{self, RichText};
use punibot_core::runtime::Runtime;
use punibot_core::skills_market;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{action_button, badge, card, code_block, compact_number, dialog_frame, small_button, systems, SkillsGen, SkillsTr};
use crate::platform;
use crate::style;

const PROVIDERS: [&str; 3] = ["all", "skills_sh", "skillhub"];

fn provider_label(provider: &str) -> &str {
    match provider {
        "skills_sh" => "skills.sh",
        "skillhub" => "SkillHub",
        other => other,
    }
}

fn provider_home(provider: &str) -> &'static str {
    if provider == "skillhub" {
        "https://skillhub.cn"
    } else {
        "https://skills.sh"
    }
}

/// One marketplace entry (see `skills_market::map_skills_sh_row` /
/// `map_skillhub_row`).
#[derive(Clone, Debug, Default)]
struct MarketSkill {
    id: String,
    skill_id: String,
    name: String,
    source: String,
    provider: String,
    installs: u64,
    downloads: u64,
    url: String,
    install_supported: bool,
    last_24h: bool,
    rank: Option<u64>,
    version: String,
    verified: bool,
    description: String,
}

impl MarketSkill {
    fn from_value(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let skill_id = s("skill_id");
        if skill_id.is_empty() {
            return None;
        }
        Some(Self {
            id: s("id"),
            name: s("name"),
            source: s("source"),
            provider: s("provider"),
            installs: v.get("installs").and_then(Value::as_u64).unwrap_or(0),
            downloads: v.get("downloads").and_then(Value::as_u64).unwrap_or(0),
            url: s("url"),
            install_supported: v.get("install_supported").and_then(Value::as_bool).unwrap_or(true),
            last_24h: s("metric") == "installs_24h",
            rank: v.get("rank").and_then(Value::as_u64),
            version: s("version"),
            verified: v.get("verified").and_then(Value::as_bool).unwrap_or(false),
            description: s("description"),
            skill_id,
        })
    }
}

fn parse_list(v: &Value) -> Vec<MarketSkill> {
    v.get("skills").and_then(Value::as_array).map(|a| a.iter().filter_map(MarketSkill::from_value).collect()).unwrap_or_default()
}

/// What background tasks write and the UI reads.
#[derive(Default)]
struct Data {
    /// provider → trending list (or error).
    trending: HashMap<String, Result<Vec<MarketSkill>, String>>,
    trending_loading: HashSet<String>,
    /// (provider, query) → results.
    results: Option<((String, String), Result<Vec<MarketSkill>, String>)>,
    searching: bool,
    installing: HashSet<String>,
    /// skill ids installed while the page was open.
    installed_now: HashSet<String>,
    /// id → (ok, message) under a row.
    notes: HashMap<String, (bool, String)>,
}

pub struct MarketTab {
    provider: String,
    query: String,
    edited_at: Option<Instant>,
    /// (provider, query) of the search last started.
    searched: Option<(String, String)>,
    data: Arc<Mutex<Data>>,
    confirm: Option<MarketSkill>,
    /// Generation of the installed-skills set the `installed` flags match.
    gen: Option<u64>,
    on_disk: HashSet<String>,
}

impl Default for MarketTab {
    fn default() -> Self {
        Self {
            provider: "all".into(),
            query: String::new(),
            edited_at: None,
            searched: None,
            data: Arc::default(),
            confirm: None,
            gen: None,
            on_disk: HashSet::new(),
        }
    }
}

impl MarketTab {
    fn load_trending(&self, ui: &egui::Ui, rt: &Runtime, state: &Arc<AppState>, ws: &Path, provider: &str) {
        self.data.lock().unwrap().trending_loading.insert(provider.to_string());
        let (st, data, ws, provider, ctx) = (state.clone(), self.data.clone(), ws.to_path_buf(), provider.to_string(), ui.ctx().clone());
        rt.spawn(async move {
            let res = skills_market::trending(&st.http, &ws, &provider).await.map(|v| parse_list(&v)).map_err(|(_, e)| e);
            let mut d = data.lock().unwrap();
            d.trending_loading.remove(&provider);
            d.trending.insert(provider, res);
            ctx.request_repaint();
        });
    }

    fn start_search(&mut self, ui: &egui::Ui, rt: &Runtime, state: &Arc<AppState>, ws: &Path) {
        let key = (self.provider.clone(), self.query.split_whitespace().collect::<Vec<_>>().join(" "));
        if self.searched.as_ref() == Some(&key) {
            return;
        }
        self.searched = Some(key.clone());
        self.data.lock().unwrap().searching = true;
        let (st, data, ws, ctx) = (state.clone(), self.data.clone(), ws.to_path_buf(), ui.ctx().clone());
        rt.spawn(async move {
            let res = skills_market::search(&st.http, &ws, &key.1, &key.0).await.map(|v| parse_list(&v)).map_err(|(_, e)| e);
            let mut d = data.lock().unwrap();
            d.searching = false;
            d.results = Some((key, res));
            ctx.request_repaint();
        });
    }

    fn install(&self, ui: &egui::Ui, rt: &Runtime, state: &Arc<AppState>, ws: &Path, skill: &MarketSkill, t: &'static SkillsTr, gen: &SkillsGen) {
        self.data.lock().unwrap().installing.insert(skill.id.clone());
        let (st, data, ws, ctx, gen) = (state.clone(), self.data.clone(), ws.to_path_buf(), ui.ctx().clone(), gen.clone());
        let skill = skill.clone();
        rt.spawn(async move {
            let disabled = st.config.read().await.agents.defaults.disabled_skills.clone();
            let params = json!({ "provider": skill.provider, "source": skill.source, "skill": skill.skill_id, "version": skill.version });
            let res = skills_market::install_skill(&st.http, &ws, &disabled, &params).await;
            // One for other systems is never offered to the model: said here, not found out later.
            let other = res.is_ok().then(|| punibot_core::skills::load_all_skills(&ws, &disabled)).into_iter().flatten().find(|s| !s.runs_here() && s.dir.as_deref().and_then(Path::file_name).is_some_and(|n| n == skill.skill_id.as_str()));
            let mut d = data.lock().unwrap();
            d.installing.remove(&skill.id);
            let note = match res {
                Ok(_) => {
                    d.installed_now.insert(skill.skill_id.clone());
                    gen.fetch_add(1, Ordering::Relaxed);
                    match other {
                        Some(s) => (false, t.installed_other.replace("{name}", &skill.name).replace("{os}", &systems(&s.os))),
                        None => (true, t.installed_to.replace("{name}", &skill.name)),
                    }
                }
                Err((_, e)) => (false, format!("{}: {e}", t.error)),
            };
            d.notes.insert(skill.id.clone(), note);
            ctx.request_repaint();
        });
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &'static SkillsTr, rt: &Runtime, state: &Arc<AppState>, ws: &Path, gen: &SkillsGen) {
        let p = style::palette(ui);
        // Re-read which skill folders exist after installs/deletes elsewhere.
        let g = gen.load(Ordering::Relaxed);
        if self.gen != Some(g) {
            self.gen = Some(g);
            self.on_disk = std::fs::read_dir(ws.join("skills"))
                .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()).collect())
                .unwrap_or_default();
            self.data.lock().unwrap().installed_now.clear();
        }

        let mut reload = false;
        ui.horizontal(|ui| {
            let edit = style::search_input(ui, "skills-market-search", &mut self.query, t.search_market, 320.0);
            if edit.changed() {
                self.edited_at = Some(Instant::now());
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.edited_at = Some(Instant::now() - Duration::from_secs(1));
            }
            let label = if self.provider == "all" { t.provider_all } else { provider_label(&self.provider) };
            crate::style::combo("skills-market-provider").selected_text(label).show_ui(ui, |ui| {
                for prov in PROVIDERS {
                    let label = if prov == "all" { t.provider_all } else { provider_label(prov) };
                    crate::style::menu_value(ui, &mut self.provider, prov.to_string(), label);
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::icon_button(ui, crate::icons::Icon::REFRESH, t.reload).clicked() {
                    reload = true;
                }
            });
        });

        let query = self.query.split_whitespace().collect::<Vec<_>>().join(" ");
        let searching_mode = query.chars().count() >= 2;
        // Search 400 ms after the last keystroke (or at once on Enter).
        if searching_mode {
            match self.edited_at {
                Some(at) if at.elapsed() >= Duration::from_millis(400) => {
                    self.edited_at = None;
                    self.start_search(ui, rt, state, ws);
                }
                Some(_) => ui.ctx().request_repaint_after(Duration::from_millis(100)),
                None if self.searched.as_ref().is_none_or(|k| k.0 != self.provider) => self.start_search(ui, rt, state, ws),
                None => {}
            }
        }
        if reload {
            if searching_mode {
                self.searched = None;
                self.start_search(ui, rt, state, ws);
            } else {
                self.data.lock().unwrap().trending.remove(&self.provider);
            }
        }
        if !searching_mode {
            let need = {
                let d = self.data.lock().unwrap();
                !d.trending.contains_key(&self.provider) && !d.trending_loading.contains(&self.provider)
            };
            if need {
                self.load_trending(ui, rt, state, ws, &self.provider.clone());
            }
        }

        // Snapshot what to draw, then release the lock.
        let (heading, list, loading) = {
            let d = self.data.lock().unwrap();
            if searching_mode {
                let res = d.results.as_ref().filter(|(k, _)| k.0 == self.provider && k.1 == query).map(|(_, r)| r.clone());
                (t.results_for.replace("{q}", &query), res, d.searching)
            } else {
                (t.trending.to_string(), d.trending.get(&self.provider).cloned(), d.trending_loading.contains(&self.provider))
            }
        };

        if let Some(Ok(items)) = &list {
            // CJK fonts load on first use (SkillHub entries are often Chinese).
            for s in items {
                crate::fonts::ensure_for(ui.ctx(), &s.name);
                crate::fonts::ensure_for(ui.ctx(), &s.description);
            }
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(heading).size(11.5).family(crate::style::sb()).color(p.muted_fg));
            if loading {
                crate::style::spinner(ui, 12.0);
            }
            if self.provider != "all" {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.link(RichText::new(format!("{} ↗", provider_home(&self.provider))).small()).clicked() {
                        platform::open_url(provider_home(&self.provider));
                    }
                });
            }
        });
        ui.add_space(2.0);

        let mut confirm = None;
        style::scroll_gutter(ui);
        egui::ScrollArea::vertical().id_salt("skills-market").auto_shrink([false, false]).show(ui, |ui| match &list {
            None if loading => {
                ui.label(RichText::new(t.loading).color(p.muted_fg));
            }
            None => {}
            Some(Err(e)) => {
                ui.add(egui::Label::new(RichText::new(format!("{}: {e}", t.error)).color(p.danger)).selectable(true));
            }
            Some(Ok(items)) if items.is_empty() => {
                ui.label(RichText::new(t.no_results).color(p.muted_fg));
            }
            Some(Ok(items)) => {
                let d = self.data.lock().unwrap();
                for skill in items {
                    // `skill.installed` was true when the list was fetched; the folder may be gone since.
                    let installed = self.on_disk.contains(&skill.skill_id) || d.installed_now.contains(&skill.skill_id);
                    let installing = d.installing.contains(&skill.id);
                    if self.row(ui, t, skill, installed, installing, d.notes.get(&skill.id)) {
                        confirm = Some(skill.clone());
                    }
                }
            }
        });
        if confirm.is_some() {
            self.confirm = confirm;
        }
        self.dialog(ui, t, rt, state, ws, gen);
    }

    /// Draws one entry; true when Install was clicked.
    fn row(&self, ui: &mut egui::Ui, t: &SkillsTr, skill: &MarketSkill, installed: bool, installing: bool, note: Option<&(bool, String)>) -> bool {
        let p = style::palette(ui);
        let mut clicked = false;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(rank) = skill.rank {
                    ui.label(RichText::new(format!("{rank}.")).color(p.muted_fg).monospace());
                }
                ui.label(RichText::new(&skill.name).family(crate::style::sb()).size(15.0));
                badge(ui, provider_label(&skill.provider), p.muted_fg);
                if skill.verified {
                    badge(ui, t.verified, p.ok);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if installed {
                        crate::icons::show(ui, crate::icons::Icon::CHECK, 16.0, p.ok);
                        ui.label(RichText::new(t.installed).color(p.ok).size(13.0));
                    } else if installing {
                        ui.label(RichText::new(t.installing).color(p.muted_fg).size(13.0));
                        crate::style::spinner(ui, 14.0);
                    } else {
                        let r = ui.add_enabled(skill.install_supported, egui::Button::new(RichText::new(t.install).family(crate::style::sb())).min_size(egui::vec2(0.0, 26.0)));
                        if r.on_disabled_hover_text(t.needs_npx).clicked() {
                            clicked = true;
                        }
                    }
                });
            });
            if !skill.description.is_empty() {
                let mut d: String = skill.description.chars().take(220).collect();
                if d.len() < skill.description.len() {
                    d.push('…');
                }
                ui.add(egui::Label::new(RichText::new(d).size(13.0).color(p.muted_fg)).wrap());
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let mut parts = vec![skill.source.clone()];
                if skill.installs > 0 {
                    let n = compact_number(skill.installs);
                    parts.push(if skill.last_24h { t.installs_24h.replace("{n}", &n) } else { t.installs.replace("{n}", &n) });
                }
                if skill.downloads > 0 {
                    parts.push(t.downloads.replace("{n}", &compact_number(skill.downloads)));
                }
                if !skill.version.is_empty() {
                    parts.push(format!("v{}", skill.version.trim_start_matches('v')));
                }
                ui.label(RichText::new(parts.join("  ·  ")).size(12.5).color(p.muted_fg));
                if !skill.url.is_empty() && ui.link(RichText::new(format!("{} ↗", t.open_page)).size(12.5)).clicked() {
                    platform::open_url(&skill.url);
                }
            });
            if let Some((ok, m)) = note {
                ui.add(egui::Label::new(RichText::new(m).size(12.5).color(if *ok { p.ok } else { p.danger })).selectable(true).wrap());
            }
        });
        clicked
    }

    fn dialog(&mut self, ui: &mut egui::Ui, t: &'static SkillsTr, rt: &Runtime, state: &Arc<AppState>, ws: &Path, gen: &SkillsGen) {
        let Some(skill) = self.confirm.clone() else { return };
        let mut done = false;
        let mut go = false;
        let resp = egui::Modal::new(egui::Id::unique("skill-install-confirm")).frame(dialog_frame(&ui.ctx().global_style())).show(ui.ctx(), |ui| {
            ui.set_max_width(520.0);
            let p = style::palette(ui);
            ui.label(RichText::new(t.install_skill_title.replace("{name}", &skill.name)).family(crate::style::sb()).size(16.0));
            ui.add_space(4.0);
            ui.label(t.install_skill_body.replace("{provider}", provider_label(&skill.provider)).replace("{source}", &skill.source));
            ui.add_space(6.0);
            match skills_market::install_command_line(&skill.provider, &skill.source, &skill.skill_id) {
                Some(cmd) => {
                    ui.label(RichText::new(t.will_run).color(p.muted_fg));
                    code_block(ui, &cmd, 80.0);
                }
                None => {
                    ui.label(RichText::new(t.will_download).color(p.muted_fg));
                    code_block(ui, &ws.join("skills").join(&skill.skill_id).display().to_string(), 60.0);
                }
            }
            if !skill.url.is_empty() && ui.link(RichText::new(format!("{} ↗", t.open_page)).small()).clicked() {
                platform::open_url(&skill.url);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if action_button(ui, t.install, p.primary, p.primary_fg).clicked() {
                    go = true;
                    done = true;
                }
                if small_button(ui, t.cancel).clicked() {
                    done = true;
                }
            });
        });
        if go {
            self.install(ui, rt, state, ws, &skill, t, gen);
        }
        if done || resp.should_close() {
            self.confirm = None;
        }
    }
}
