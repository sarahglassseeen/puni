//! The model menu under the composer: the models of every provider that is set
//! up, under their provider, the one in use checked. Typing searches them and
//! the other models those providers offer (their `/models` list): picking one
//! of those adds it with the usual settings. A pick becomes the main model, so
//! new chats, helpers and scheduled work use it too. The settings of each model
//! (limits, temperature, thinking, pictures) live with its provider in
//! Settings, Providers.

use eframe::egui::{self, RichText};
use punibot_core::config::{self, Config, ModelChoice, PROVIDER_SPECS};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::i18n::Tr;
use crate::icons::Icon;
use crate::style;

/// A provider's model list, as far as it came.
#[derive(Clone)]
enum Listed {
    Loading,
    Ready(Vec<String>),
    Failed,
}

/// What was chosen in the menu.
pub enum Pick {
    /// A model there already (its preset's name).
    Model(String),
    /// A model from a provider's list, to be added first.
    New { provider: String, model: String },
    /// Open Settings, Providers.
    Manage,
}

#[derive(Default)]
pub struct ModelMenu {
    pub choices: Vec<ModelChoice>,
    /// The main model (`modelPreset`).
    pub main: Option<String>,
    /// The old default model's id, shown while no preset is the main one.
    fallback_label: Option<String>,
    /// Providers that can be called and asked for their models.
    listable: Vec<String>,
    search: String,
    lists: Arc<Mutex<HashMap<String, Listed>>>,
    cfg: Option<Arc<Config>>,
    /// The menu is open (its search field got the keyboard when it opened).
    open: bool,
    /// Per model (preset name; "" for the old default model): the thinking
    /// levels it takes and the level its own settings give.
    efforts: HashMap<String, (Vec<&'static str>, Option<String>)>,
}

impl ModelMenu {
    pub fn reload(&mut self, cfg: &Config) {
        self.choices = config::model_choices(cfg);
        self.main = config::main_model(cfg);
        let short = cfg.agents.defaults.model.rsplit('/').next().unwrap_or("").trim().to_string();
        self.fallback_label = (!short.is_empty()).then_some(short);
        let registry = PROVIDER_SPECS.iter().filter(|s| !s.transcription_only && s.settings_alias_for.is_empty()).map(|s| s.name.to_string());
        let custom = cfg.providers.keys().filter(|k| punibot_core::registry::find_provider_spec(k).is_none()).cloned();
        self.listable = custom.chain(registry).filter(|n| config::provider_ready(cfg, n) && punibot_core::model_list::can_list(n)).collect();
        self.cfg = Some(Arc::new(cfg.clone()));
        self.refresh_efforts();
        // A new key may make a list work that failed before.
        self.lists.lock().unwrap().retain(|_, l| matches!(l, Listed::Ready(_)));
    }

    /// The thinking levels of each model (the chip beside the model pill),
    /// again: a level a model refused in a turn is no longer one of its own.
    pub fn refresh_efforts(&mut self) {
        let Some(cfg) = self.cfg.clone() else { return };
        let levels = |name: Option<&str>| {
            let rt = config::resolve_model_runtime(&cfg, name);
            // "High" in the settings is the level "high".
            let own = rt.preset_effort.as_deref().map(|e| punibot_core::effort::normalize(e).ok().flatten().map_or_else(|| e.trim().to_string(), str::to_string));
            (punibot_core::providers::effort_levels(&rt), own)
        };
        self.efforts = self.choices.iter().map(|c| (c.name.clone(), levels(Some(&c.name)))).collect();
        self.efforts.insert(String::new(), levels(None));
    }

    /// The menu was closed: the next opening starts with an empty search.
    pub fn closed(&mut self) {
        if std::mem::take(&mut self.open) {
            self.search.clear();
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.choices.iter().any(|c| c.name == name)
    }

    /// The words on the composer's pill: the chat's model, else the main one.
    pub fn label(&self, chosen: Option<&str>, t: &Tr) -> String {
        let name = chosen.filter(|n| self.has(n)).or(self.main.as_deref());
        match name.and_then(|n| self.choices.iter().find(|c| c.name == n)) {
            Some(c) => c.short().to_string(),
            None => self.fallback_label.clone().unwrap_or_else(|| t.choose_model.to_string()),
        }
    }

    /// The thinking levels the chat's model takes (empty: it takes none) and
    /// the level its own settings give ("Auto").
    pub fn efforts(&self, chosen: Option<&str>) -> (&[&'static str], Option<&str>) {
        let name = chosen.filter(|n| self.has(n)).or(self.main.as_deref()).unwrap_or("");
        match self.efforts.get(name).or_else(|| self.efforts.get("")) {
            Some((levels, own)) => (levels.as_slice(), own.as_deref()),
            None => (&[], None),
        }
    }

    /// The provider of the chat's model, for the pill's tooltip.
    pub fn provider_of(&self, chosen: Option<&str>) -> Option<String> {
        let name = chosen.filter(|n| self.has(n)).or(self.main.as_deref())?;
        self.choices.iter().find(|c| c.name == name).map(|c| config::provider_label(&c.provider))
    }

    fn fetch(&self, rt: &Runtime, state: &Arc<AppState>, ctx: &egui::Context, provider: &str) {
        {
            let mut lists = self.lists.lock().unwrap();
            if lists.contains_key(provider) {
                return;
            }
            lists.insert(provider.to_string(), Listed::Loading);
        }
        let Some(cfg) = self.cfg.clone() else { return };
        let (lists, http, ctx, name) = (self.lists.clone(), state.http.clone(), ctx.clone(), provider.to_string());
        rt.spawn(async move {
            let result = match punibot_core::model_list::list_models(&http, &cfg, &name).await {
                Ok(ids) => Listed::Ready(ids),
                Err(_) => Listed::Failed,
            };
            lists.lock().unwrap().insert(name, result);
            ctx.request_repaint();
        });
    }

    /// The menu's content (inside the popup). `chosen`: the chat's own pick.
    pub fn show(&mut self, ui: &mut egui::Ui, chosen: Option<&str>, rt: &Runtime, state: &Arc<AppState>, t: &Tr) -> Option<Pick> {
        let p = *style::palette(ui);
        let current = chosen.filter(|n| self.has(n)).or(self.main.as_deref()).map(str::to_string);
        let mut pick = None;
        ui.set_min_width(300.0);
        ui.set_max_width(360.0);
        if !self.choices.is_empty() || !self.listable.is_empty() {
            let field = style::search_input(ui, "model-menu-search", &mut self.search, t.model_list_search, ui.available_width());
            // Typing right away filters the list.
            if !std::mem::replace(&mut self.open, true) {
                field.request_focus();
            }
            ui.add_space(4.0);
        }
        let needle = self.search.trim().to_lowercase();
        let searching = !needle.is_empty();
        if searching {
            for provider in self.listable.clone() {
                self.fetch(rt, state, ui.ctx(), &provider);
            }
        }
        // The providers with models first (in the order of the list), then
        // the others that can be searched.
        let mut providers: Vec<String> = Vec::new();
        for c in &self.choices {
            if !providers.contains(&c.provider) {
                providers.push(c.provider.clone());
            }
        }
        if searching {
            let mut more: Vec<String> = self.listable.iter().filter(|n| !providers.contains(n)).cloned().collect();
            more.sort_by_key(|n| config::provider_label(n).to_lowercase());
            providers.extend(more);
        }
        let lists = self.lists.lock().unwrap().clone();
        let mut shown = 0;
        egui::ScrollArea::vertical().id_salt("model-menu-list").max_height(380.0).auto_shrink([false, true]).show(ui, |ui| {
            for provider in &providers {
                let mine: Vec<&ModelChoice> = self
                    .choices
                    .iter()
                    .filter(|c| &c.provider == provider)
                    .filter(|c| !searching || c.name.to_lowercase().contains(&needle) || c.model.to_lowercase().contains(&needle))
                    .collect();
                let (extra, loading): (Vec<String>, bool) = match lists.get(provider) {
                    Some(Listed::Ready(ids)) if searching => (
                        ids.iter()
                            .filter(|id| id.to_lowercase().contains(&needle))
                            .filter(|id| !self.choices.iter().any(|c| &c.provider == provider && (&c.model == *id || c.short() == id.as_str())))
                            .take(30)
                            .cloned()
                            .collect(),
                        false,
                    ),
                    Some(Listed::Loading) if searching => (Vec::new(), true),
                    _ => (Vec::new(), false),
                };
                if mine.is_empty() && extra.is_empty() && !loading {
                    continue;
                }
                ui.add_space(if shown == 0 { 2.0 } else { 6.0 });
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.label(RichText::new(config::provider_label(provider)).size(11.5).color(p.muted_fg));
                    if loading {
                        ui.add(egui::Spinner::new().size(11.0).color(p.muted_fg));
                    }
                });
                for c in mine {
                    shown += 1;
                    // A preset with a name of its own shows it next to the model.
                    let of_combo = self.cfg.as_ref().filter(|_| c.provider == config::COMBO).map(|cfg| config::combo_models(cfg, &c.name).join(" → "));
                    let label = if let Some(models) = &of_combo {
                        RichText::new(format!("{} · {models}", c.name))
                    } else if config::preset_has_own_name(&c.name, &c.model) {
                        RichText::new(format!("{} · {}", c.name, c.short()))
                    } else {
                        RichText::new(c.short())
                    };
                    if style::menu_item(ui, current.as_deref() == Some(c.name.as_str()), label).on_hover_text(of_combo.as_ref().unwrap_or(&c.model)).clicked() {
                        pick = Some(Pick::Model(c.name.clone()));
                    }
                }
                for id in extra {
                    shown += 1;
                    let resp = style::menu_item(ui, false, RichText::new(format!("+ {id}")).color(p.muted_fg)).on_hover_text(t.model_add_hint);
                    if resp.clicked() {
                        pick = Some(Pick::New { provider: provider.clone(), model: id });
                    }
                }
            }
            if shown == 0 {
                ui.add_space(6.0);
                let text = if searching { t.model_none_found } else { t.model_none_yet };
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(p.muted_fg)).wrap());
                ui.add_space(6.0);
            }
        });
        ui.add_space(2.0);
        style::row_rule(ui);
        if style::menu_action(ui, Icon::SLIDERS, t.manage_models, false).clicked() {
            pick = Some(Pick::Manage);
        }
        if pick.is_some() {
            self.search.clear();
            ui.close();
        }
        pick
    }
}
