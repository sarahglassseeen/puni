//! Settings window: desktop preferences, providers with their models (keys,
//! addresses, and per model its limits, temperature, thinking and pictures),
//! MCP servers and Agent Plugins.

use eframe::egui::{self, RichText};
use punibot_core::config::{save_config, Config, ModelApiConfig, ModelPresetConfig, ProviderConfig, PROVIDER_SPECS};
use punibot_core::registry::ProviderSpec;
use punibot_core::registry::find_provider_spec;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::i18n::{Lang, Tr};
use crate::platform;
use crate::prefs::{Prefs, ThemeChoice};

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    General,
    Providers,
    Channels,
    Remote,
    Mcp,
    Plugins,
    Api,
    Coding,
    Voice,
    /// The owner's rules (`punibot_core::rules`).
    Rules,
    /// One of the island's own settings sections (`SettingsWindow::island_tab`).
    Island,
}

/// One provider's settings as edited in the form (JSON maps as text).
#[derive(Default, Clone)]
struct ProviderEdit {
    key: String,
    base: String,
    use_proxy: bool,
    /// "" (automatic) | "chat_completions" | "responses" | "anthropic_messages"
    api: String,
    thinking_style: String,
    headers: String,
    query: String,
    body: String,
    region: String,
    profile: String,
    /// Kept from the loaded config (not edited here).
    display_name: Option<String>,
    supported_apis: Vec<String>,
    /// Keys of the provider and of its `api` object that the form does not show.
    extra: serde_json::Map<String, Value>,
    api_extra: serde_json::Map<String, Value>,
    /// Gemini Web: a cookie file just read (`Ok`: the header), to save now.
    import: Option<Result<String, String>>,
    /// The line shown under the form after the last import.
    import_note: Option<(String, bool)>,
}

fn map_text<T: serde::Serialize>(v: &Option<T>) -> String {
    v.as_ref().map(|m| serde_json::to_string_pretty(m).unwrap_or_default()).unwrap_or_default()
}

impl ProviderEdit {
    fn from(p: Option<&ProviderConfig>) -> Self {
        let Some(p) = p else { return Self::default() };
        Self {
            key: p.api_key.clone().unwrap_or_default(),
            base: p.api_base.clone().unwrap_or_default(),
            use_proxy: p.use_proxy,
            api: p.api.as_ref().and_then(|a| a.preferred_api.clone()).unwrap_or_default(),
            thinking_style: p.thinking_style.clone().unwrap_or_default(),
            headers: map_text(&p.extra_headers),
            query: map_text(&p.extra_query),
            body: map_text(&p.extra_body),
            region: p.region.clone().unwrap_or_default(),
            profile: p.profile.clone().unwrap_or_default(),
            display_name: p.display_name.clone(),
            supported_apis: p.api.as_ref().map(|a| a.supported_apis.clone()).unwrap_or_default(),
            extra: p.extra.clone(),
            api_extra: p.api.as_ref().map(|a| a.extra.clone()).unwrap_or_default(),
            import: None,
            import_note: None,
        }
    }

    fn to_config(&self, name: &str) -> Result<ProviderConfig, String> {
        fn text(s: &str) -> Option<String> {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        fn json_map(s: &str, what: &str, name: &str) -> Result<Option<HashMap<String, String>>, String> {
            if s.trim().is_empty() {
                return Ok(None);
            }
            let v: Value = serde_json::from_str(s).map_err(|e| format!("{name}: {what}: {e}"))?;
            let obj = v.as_object().ok_or_else(|| format!("{name}: {what} must be a JSON object"))?;
            Ok(Some(obj.iter().map(|(k, v)| (k.clone(), v.as_str().map(ToString::to_string).unwrap_or_else(|| v.to_string()))).collect()))
        }
        let body = if self.body.trim().is_empty() {
            None
        } else {
            let v: Value = serde_json::from_str(&self.body).map_err(|e| format!("{name}: extraBody: {e}"))?;
            if !v.is_object() {
                return Err(format!("{name}: extraBody must be a JSON object"));
            }
            Some(v)
        };
        let api = text(&self.api).map(|a| {
            let mut supported = self.supported_apis.clone();
            if !supported.contains(&a) {
                supported.insert(0, a.clone());
            }
            ModelApiConfig { supported_apis: supported, preferred_api: Some(a), extra: self.api_extra.clone() }
        });
        Ok(ProviderConfig {
            api_key: text(&self.key),
            api_base: text(&self.base),
            display_name: self.display_name.clone(),
            thinking_style: text(&self.thinking_style),
            use_proxy: self.use_proxy,
            region: text(&self.region),
            profile: text(&self.profile),
            api,
            extra_headers: json_map(&self.headers, "extraHeaders", name)?,
            extra_query: json_map(&self.query, "extraQuery", name)?,
            extra_body: body,
            extra: self.extra.clone(),
        })
    }

    fn is_set(&self) -> bool {
        !self.key.trim().is_empty() || !self.base.trim().is_empty()
    }
}

/// The forms of all providers, with what `cfg` has for them.
fn forms_of(cfg: &Config) -> BTreeMap<String, ProviderEdit> {
    let mut forms: BTreeMap<String, ProviderEdit> = PROVIDER_SPECS.iter().map(|s| (s.name.to_string(), ProviderEdit::from(cfg.providers.get(s.name)))).collect();
    for (name, p) in &cfg.providers {
        forms.entry(name.clone()).or_insert_with(|| ProviderEdit::from(Some(p)));
    }
    forms
}

/// The providers the forms describe; empty forms are left out.
fn from_forms(forms: &BTreeMap<String, ProviderEdit>) -> Result<BTreeMap<String, ProviderConfig>, String> {
    let mut out = BTreeMap::new();
    for (name, edit) in forms {
        let p = edit.to_config(name)?;
        let keep = p.api_key.is_some()
            || p.api_base.is_some()
            || p.extra_headers.is_some()
            || p.extra_query.is_some()
            || p.extra_body.is_some()
            || p.display_name.is_some()
            || p.api.is_some()
            || p.thinking_style.is_some()
            || p.use_proxy
            || p.region.is_some()
            || p.profile.is_some()
            || find_provider_spec(name).is_none();
        if keep {
            out.insert(name.clone(), p);
        }
    }
    Ok(out)
}

fn proxy_of(typed: &str) -> Option<String> {
    let typed = typed.trim();
    (!typed.is_empty()).then(|| typed.to_string())
}

/// `cfg` as this window gives it back when nothing was changed in it.
fn unchanged(cfg: &Config, forms: &BTreeMap<String, ProviderEdit>) -> Config {
    let mut base = cfg.clone();
    if let Ok(p) = from_forms(forms) {
        base.providers = p;
    }
    base.network.proxy = cfg.network.proxy.as_deref().and_then(proxy_of);
    base
}

/// What two sides made of a value they both began with (`base`): what `mine`
/// changed (also what it took away), and else what stands there now (`live`).
/// Objects are looked at key by key, however deep; `mine` wins where both
/// changed the same.
fn both_changes(base: Option<&Value>, mine: Option<&Value>, live: Option<&Value>) -> Option<Value> {
    if mine == base {
        return live.cloned();
    }
    let (Some(Value::Object(m)), Some(Value::Object(l))) = (mine, live) else { return mine.cloned() };
    let keys: BTreeSet<&String> = m.keys().chain(l.keys()).collect();
    let part = |k: &String| Some((k.clone(), both_changes(base.and_then(|b| b.get(k)), m.get(k), l.get(k))?));
    Some(Value::Object(keys.into_iter().filter_map(part).collect()))
}

/// [`both_changes`] of one part of the settings.
fn joined<T: serde::Serialize + serde::de::DeserializeOwned + Clone>(base: &T, mine: &T, live: &T) -> T {
    let json = |part: &T| serde_json::to_value(part).ok();
    let all = both_changes(json(base).as_ref(), json(mine).as_ref(), json(live).as_ref());
    all.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_else(|| mine.clone())
}

/// The settings to save: those there are now (`live`), with what was changed in
/// this window (`mine`) since it was opened or last saved (`base`). What
/// changed elsewhere meanwhile stays: `/model` typed on the phone, a skill
/// switched off, cookies that were renewed.
fn merged(base: &Config, mine: &Config, live: &Config) -> Config {
    let mut next = live.clone();
    next.providers = joined(&base.providers, &mine.providers, &live.providers);
    next.network = joined(&base.network, &mine.network, &live.network);
    next.tools.restrict_to_workspace = joined(&base.tools.restrict_to_workspace, &mine.tools.restrict_to_workspace, &live.tools.restrict_to_workspace);
    next.tools.exec.enable = joined(&base.tools.exec.enable, &mine.tools.exec.enable, &live.tools.exec.enable);
    next.tools.coding = joined(&base.tools.coding, &mine.tools.coding, &live.tools.coding);
    next.tts = joined(&base.tts, &mine.tts, &live.tts);
    let (b, m, l) = (&base.agents.defaults, &mine.agents.defaults, &live.agents.defaults);
    let d = &mut next.agents.defaults;
    *d = joined(b, m, l);
    // The main model and its copy in the defaults (`config::set_main_model`)
    // belong together: both come from whoever chose it.
    let chosen_here = m.model_preset != b.model_preset;
    if chosen_here || l.model_preset != b.model_preset {
        let from = if chosen_here { m } else { l };
        (d.model_preset, d.model, d.provider) = (from.model_preset.clone(), from.model.clone(), from.provider.clone());
        (d.max_tokens, d.context_window_tokens, d.temperature, d.reasoning_effort) = (from.max_tokens, from.context_window_tokens, from.temperature, from.reasoning_effort.clone());
    }
    // The agent may have set this one for the time being (the tool `my`):
    // that is not written down.
    d.max_tool_iterations = m.max_tool_iterations;
    next
}

pub struct SettingsWindow {
    pub open: bool,
    tab: Tab,
    /// The island section shown when `tab` is `Tab::Island` (`tab:<n>` / `plugin:<id>`).
    island_tab: String,
    cfg: Config,
    /// The settings as they were when the window was opened or last saved
    /// ([`merged`]).
    base: Config,
    /// provider name -> form state.
    providers: BTreeMap<String, ProviderEdit>,
    filter: String,
    proxy: String,
    new_endpoint: String,
    /// provider name -> the model id typed (or picked) to add to it.
    new_model: HashMap<String, String>,
    /// Model ids per provider, read from its `/models` endpoint.
    model_lists: Arc<Mutex<HashMap<String, ModelList>>>,
    model_search: String,
    status: Option<String>,
    /// provider name -> sign-in status line, written by background tasks.
    login: Arc<Mutex<HashMap<String, String>>>,
    mcp: crate::mcp_page::McpPage,
    coding: crate::coding_page::CodingPage,
    voice: crate::voice_page::VoicePage,
    /// "Import from nanobot": preview of `~/.nanobot/config.json`, the parts
    /// chosen, and the result line.
    import_preview: Option<Result<punibot_core::config::ImportPreview, String>>,
    import_choice: punibot_core::config::ImportChoice,
    import_msg: Option<String>,
    channels: crate::channels_page::ChannelsPage,
    /// The local Gemini Web API server (`geminiApi`).
    api: punibot_core::gemini_api::Settings,
    api_port: String,
    /// The owner's rules (`rules` in config.json) and their page.
    rules: punibot_core::rules::Settings,
    rules_page: crate::rules_page::RulesPage,
    /// PUNI Remote (`remote` in config.json) and its settings page.
    remote: punibot_core::remote::Settings,
    remote_page: crate::remote_page::RemotePage,
}

#[derive(Default)]
pub struct Outcome {
    pub look_changed: bool,
    pub config_saved: bool,
    pub autostart_changed: bool,
    /// An island settings section is shown: its id and the area (in points)
    /// where the island's settings window goes.
    pub island: Option<(String, egui::Rect)>,
    /// Settings, Voice asked to hear a line with the voice settings in the form.
    pub speak_test: Option<(String, punibot_core::config::TtsConfig)>,
    /// Settings, Voice: teach "Hey PUNI" the user's voice, or forget it.
    pub wake_action: Option<crate::voice_page::WakeAction>,
}

const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max", "adaptive"];
const APIS: &[(&str, &str)] = &[("chat_completions", "Chat Completions"), ("responses", "Responses"), ("anthropic_messages", "Anthropic Messages")];
const THINKING_STYLES: &[&str] = &["thinking_type", "enable_thinking", "reasoning_split"];

/// A provider's model list as fetched for the Model page.
#[derive(Clone)]
enum ModelList {
    Loading,
    Ready(Vec<String>),
    Failed(String),
}

/// What the model fields need to offer model names: the lists, the config
/// with unsaved provider edits, and which providers have a key or base set.
struct Catalog<'a> {
    lists: Arc<Mutex<HashMap<String, ModelList>>>,
    cfg: Arc<Config>,
    configured: HashSet<String>,
    rt: &'a Runtime,
    state: Arc<AppState>,
    search: &'a mut String,
}

impl Catalog<'_> {
    /// Configured providers, and local servers (Ollama, LM Studio, …) that
    /// need no key, can be asked for their models.
    fn listable(&self, provider: &str) -> bool {
        let local = find_provider_spec(provider).is_some_and(|s| s.is_local);
        (local || self.configured.contains(provider)) && punibot_core::model_list::can_list(provider)
    }

    fn get(&self, provider: &str) -> Option<ModelList> {
        self.lists.lock().unwrap().get(provider).cloned()
    }

    /// Start fetching `provider`'s models unless already done (or `force`).
    fn fetch(&self, ctx: &egui::Context, provider: &str, force: bool) {
        {
            let mut lists = self.lists.lock().unwrap();
            if !force && lists.contains_key(provider) {
                return;
            }
            lists.insert(provider.to_string(), ModelList::Loading);
        }
        let (lists, cfg, http, ctx, name) = (self.lists.clone(), self.cfg.clone(), self.state.http.clone(), ctx.clone(), provider.to_string());
        self.rt.spawn(async move {
            let result = match punibot_core::model_list::list_models(&http, &cfg, &name).await {
                Ok(ids) => ModelList::Ready(ids),
                Err(e) => ModelList::Failed(e),
            };
            lists.lock().unwrap().insert(name, result);
            ctx.request_repaint();
        });
    }
}

/// A model id to add to `provider`: typed, or picked from the provider's
/// own list (fetched once the provider is set up). `true` when it is to be
/// added now (the button, or Enter in the field).
fn model_add_field(ui: &mut egui::Ui, id: &str, t: &Tr, provider: &str, model: &mut String, cat: &mut Catalog) -> bool {
    let p = *crate::style::palette(ui);
    let listable = cat.listable(provider);
    if listable {
        cat.fetch(ui.ctx(), provider, false);
    }
    let list = if listable { cat.get(provider) } else { None };
    let mut add = false;
    ui.horizontal(|ui| {
        let field = ui.add(crate::style::line_edit(model).hint_text(t.model_id_hint).desired_width(260.0));
        if field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !model.trim().is_empty() {
            add = true;
        }
        if ui.add_enabled(!model.trim().is_empty(), egui::Button::new(t.add_model)).clicked() {
            add = true;
        }
        match &list {
            Some(ModelList::Ready(ids)) if !ids.is_empty() => {
                let label = t.model_list_pick.replace("{n}", &ids.len().to_string());
                let resp = crate::style::pill_with(ui, Some(crate::icons::Icon::CPU), &label, true, true);
                egui::Popup::menu(&resp).align(egui::RectAlign::BOTTOM_START).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                    ui.set_min_width(300.0);
                    ui.add(crate::style::line_edit(cat.search).hint_text(t.model_list_search).desired_width(f32::INFINITY));
                    ui.add_space(4.0);
                    let needle = cat.search.trim().to_lowercase();
                    egui::ScrollArea::vertical().id_salt(("model-list", id)).max_height(340.0).show(ui, |ui| {
                        for m in ids.iter().filter(|m| needle.is_empty() || m.to_lowercase().contains(&needle)) {
                            if crate::style::menu_item(ui, *model == *m, m.as_str()).clicked() {
                                *model = m.clone();
                                cat.search.clear();
                                ui.close();
                            }
                        }
                    });
                });
            }
            Some(ModelList::Loading) => {
                ui.add(egui::Spinner::new().size(14.0).color(p.accent));
                ui.label(RichText::new(t.model_list_loading).size(12.5).color(p.muted_fg));
            }
            _ => {}
        }
        if listable && !matches!(list, Some(ModelList::Loading)) && crate::style::icon_button(ui, crate::icons::Icon::REFRESH, t.reload).clicked() {
            cat.fetch(ui.ctx(), provider, true);
        }
    });
    match &list {
        Some(ModelList::Ready(ids)) if ids.is_empty() => {
            ui.label(RichText::new(t.model_list_empty).size(12.5).color(p.muted_fg));
        }
        Some(ModelList::Failed(e)) => {
            let short: String = e.chars().take(160).collect();
            ui.add(egui::Label::new(RichText::new(t.model_list_failed.replace("{e}", &short)).size(12.0).color(p.warn)).wrap()).on_hover_text(e.as_str());
        }
        _ => {}
    }
    add
}

fn effort_combo(ui: &mut egui::Ui, id: &str, t: &Tr, value: &mut Option<String>) {
    let label = value.clone().unwrap_or_else(|| t.auto.to_string());
    // Wide enough for "Tự chọn" and "adaptive" in the list, not cut to "Tự c…".
    crate::style::combo(id).selected_text(label).width(150.0).show_ui(ui, |ui| {
        crate::style::menu_value(ui, value, None, t.auto);
        for e in EFFORTS {
            crate::style::menu_value(ui, value, Some(e.to_string()), *e);
        }
    });
}

/// A token limit the model may decide (0): a switch, and the number only while
/// the switch is off. `start` is the number it begins with then.
fn limit_field(ui: &mut egui::Ui, t: &Tr, value: &mut u32, start: u32, range: std::ops::RangeInclusive<u32>, speed: f64) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let mut auto = *value == 0;
        let mut toggled = crate::style::switch(ui, &mut auto).on_hover_text(t.auto_limit_tip).changed();
        let label = ui.add(egui::Label::new(t.auto_limit).sense(egui::Sense::click())).on_hover_text(t.auto_limit_tip);
        if label.clicked() {
            auto = !auto;
            toggled = true;
        }
        if toggled {
            *value = if auto { 0 } else { start };
        }
        if *value != 0 {
            ui.add(egui::DragValue::new(value).range(range).speed(speed));
        }
    });
}

/// What a provider's model list asks for, done once the page is drawn.
enum ModelAction {
    Add { provider: String, model: String },
    Main(String),
    Remove(String),
}

/// The settings of one model: how long its answers and its context may be,
/// temperature, thinking effort, and whether it reads pictures.
fn model_settings(ui: &mut egui::Ui, id: &str, t: &Tr, preset: &mut ModelPresetConfig) {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
        ui.label(t.max_tokens);
        limit_field(ui, t, &mut preset.max_tokens, 16_384, 256..=400_000, 64.0);
        ui.end_row();
        ui.label(t.context_window);
        limit_field(ui, t, &mut preset.context_window_tokens, 128_000, 4_096..=10_000_000, 1024.0);
        ui.end_row();
        ui.label(t.temperature);
        ui.vertical(|ui| {
            crate::style::slider(ui, &mut preset.temperature, 0.0..=2.0, 0.05, Some(2));
            if punibot_core::providers::thinks_at_one(&preset.model, preset.reasoning_effort.as_deref()) {
                // (It counts in a chat with thinking switched off, and for titles.)
                let muted = crate::style::palette(ui).muted_fg;
                ui.label(RichText::new(t.temperature_own).size(12.0).color(muted));
            }
        });
        ui.end_row();
        ui.label(t.reasoning_effort);
        effort_combo(ui, &format!("{id}-effort"), t, &mut preset.reasoning_effort);
        ui.end_row();
        ui.label(t.image_input);
        let mut on = preset.supports_images.unwrap_or(true);
        if crate::style::check(ui, &mut on, t.image_input_help).changed() {
            preset.supports_images = if on { None } else { Some(false) };
        }
        ui.end_row();
    });
}

/// The models of one provider, each with its settings, and a field to add
/// one (typed, or picked from the provider's list).
fn provider_models(ui: &mut egui::Ui, t: &Tr, provider: &str, cfg: &mut Config, new_model: &mut String, cat: &mut Catalog, actions: &mut Vec<ModelAction>) {
    let p = *crate::style::palette(ui);
    let main = punibot_core::config::main_model(cfg);
    let mine: Vec<String> = cfg
        .agents
        .defaults
        .model_presets
        .iter()
        .filter(|(_, m)| punibot_core::config::resolve_provider_name(&cat.cfg, &m.provider, &m.model) == provider)
        .map(|(n, _)| n.clone())
        .collect();
    ui.add_space(10.0);
    crate::style::row_rule(ui);
    ui.horizontal(|ui| {
        ui.label(crate::style::strong(t.models_section, 14.0).color(p.fg));
        crate::style::count_badge(ui, mine.len());
    });
    ui.add(egui::Label::new(RichText::new(t.provider_models_help).size(12.5).color(p.muted_fg)).wrap());
    ui.add_space(6.0);
    for name in &mine {
        let Some(preset) = cfg.agents.defaults.model_presets.get_mut(name) else { continue };
        let short = preset.model.rsplit_once('/').filter(|(pre, _)| punibot_core::registry::normalize_name(pre) == punibot_core::registry::normalize_name(provider)).map(|(_, m)| m.to_string()).unwrap_or_else(|| preset.model.clone());
        let is_main = main.as_deref() == Some(name.as_str());
        let mut job = egui::text::LayoutJob::default();
        job.append(&short, 0.0, egui::TextFormat { font_id: egui::FontId::proportional(14.0), color: p.fg, valign: egui::Align::Center, ..Default::default() });
        if punibot_core::config::preset_has_own_name(name, &preset.model) {
            job.append(&format!("   {name}"), 0.0, egui::TextFormat { font_id: egui::FontId::proportional(12.5), color: p.muted_fg, valign: egui::Align::Center, ..Default::default() });
        }
        if is_main {
            job.append(&format!("   {}", t.main_badge), 0.0, egui::TextFormat { font_id: egui::FontId::proportional(12.5), color: p.accent, valign: egui::Align::Center, ..Default::default() });
        }
        crate::style::card(ui, |ui| {
            crate::style::collapsing(job).id_salt(("provider-model", provider, name.as_str())).show(ui, |ui| {
                model_settings(ui, &format!("model-{provider}-{name}"), t, preset);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if !is_main && crate::style::secondary_button(ui, Some(crate::icons::Icon::CHECK), t.set_main).clicked() {
                        actions.push(ModelAction::Main(name.clone()));
                    }
                    if crate::style::row_action(ui, crate::icons::Icon::TRASH, t.remove, true).clicked() {
                        actions.push(ModelAction::Remove(name.clone()));
                    }
                });
            });
        });
    }
    if mine.is_empty() {
        ui.label(RichText::new(t.provider_no_models).size(12.5).color(p.muted_fg));
    }
    ui.add_space(4.0);
    if model_add_field(ui, &format!("add-model-{provider}"), t, provider, new_model, cat) {
        actions.push(ModelAction::Add { provider: provider.to_string(), model: new_model.trim().to_string() });
        new_model.clear();
    }
}

impl SettingsWindow {
    pub fn new(cfg: Config) -> Self {
        let providers = forms_of(&cfg);
        let api = punibot_core::gemini_api::Settings::from_config(&cfg);
        let rules = punibot_core::rules::Settings::from_config(&cfg);
        let remote = punibot_core::remote::Settings::from_config(&cfg);
        let remote_page = crate::remote_page::RemotePage::new(&remote);
        Self {
            open: true,
            tab: Tab::General,
            island_tab: String::new(),
            proxy: cfg.network.proxy.clone().unwrap_or_default(),
            base: unchanged(&cfg, &providers),
            cfg,
            providers,
            filter: String::new(),
            new_endpoint: String::new(),
            new_model: HashMap::new(),
            model_lists: Arc::new(Mutex::new(HashMap::new())),
            model_search: String::new(),
            status: None,
            login: Arc::new(Mutex::new(HashMap::new())),
            mcp: crate::mcp_page::McpPage::default(),
            coding: crate::coding_page::CodingPage::default(),
            voice: crate::voice_page::VoicePage::default(),
            import_preview: None,
            import_choice: punibot_core::config::ImportChoice { models: true, channels: true, mcp: true, tools: false, workspace: false },
            import_msg: None,
            channels: crate::channels_page::ChannelsPage::default(),
            api_port: api.port.to_string(),
            api,
            rules,
            rules_page: Default::default(),
            remote,
            remote_page,
        }
    }

    /// Named OpenAI-compatible endpoints (config entries that are not registry providers).
    fn custom_names(&self) -> Vec<String> {
        self.providers.keys().filter(|k| find_provider_spec(k).is_none()).cloned().collect()
    }

    fn save(&mut self, rt: &Runtime, state: &Arc<AppState>, lang: &Lang) -> Result<(), String> {
        if self.tab == Tab::Api || self.api.enabled {
            self.api.port = self.api_port.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| "port: 1–65535".to_string())?;
        } else if let Ok(port) = self.api_port.trim().parse::<u16>() {
            if port > 0 {
                self.api.port = port;
            }
        }
        self.api.host = self.api.host.trim().to_string();
        if self.api.host.is_empty() {
            self.api.host = "127.0.0.1".into();
        }
        let api = self.api.clone();
        if self.tab == Tab::Remote || self.remote.enabled {
            self.remote_page.commit(&mut self.remote, lang)?;
        } else if let Ok(port) = self.remote_page.port_text.trim().parse::<u16>() {
            if port > 0 {
                self.remote.port = port;
                self.remote.device_name = self.remote.device_name.trim().to_string();
            }
        }
        let remote = self.remote.clone();
        // RULES.md is written first: the rules of older versions now stand in it.
        self.rules_page.commit(&mut self.rules)?;
        let rules = self.rules.clone();
        self.cfg.providers = from_forms(&self.providers)?;
        self.cfg.network.proxy = proxy_of(&self.proxy);
        // (One that was there when it was chosen and is not now, on a drive
        // that is not plugged in, does not keep the rest from being saved.)
        let folder = self.cfg.agents.defaults.project_folder.trim().to_string();
        if !folder.is_empty() && folder != self.base.agents.defaults.project_folder && !punibot_core::state::folder_is_there(&folder) {
            return Err(crate::i18n::tr(lang).default_workspace_gone.replace("{x}", &folder));
        }
        self.cfg.agents.defaults.project_folder = folder;
        // Write only what this window edits over the live config, so changes
        // made elsewhere while it was open (skills switched on the Skills page,
        // a channel token saved by a QR sign-in, …) are kept.
        let saved = rt.block_on(async {
            let mut live = state.config.write().await;
            let mut next = merged(&self.base, &self.cfg, &live);
            api.write(&mut next);
            rules.write(&mut next);
            remote.write(&mut next);
            save_config(&next).map_err(|e| e.to_string())?;
            *live = next.clone();
            Ok::<_, String>(next)
        })?;
        self.providers = forms_of(&saved);
        self.proxy = saved.network.proxy.clone().unwrap_or_default();
        self.base = unchanged(&saved, &self.providers);
        self.cfg = saved;
        // A new key or a top-up: every model gets a new chance.
        state.model_health.clear();
        let st = state.clone();
        rt.spawn(async move { punibot_core::gemini_api::sync(&st).await });
        let st = state.clone();
        rt.spawn(async move { punibot_core::remote::sync(&st).await });
        Ok(())
    }

    /// Settings as a page in the main area: sections on the left, the
    /// section on the right, Save at the bottom.
    /// Open on the Channels section (the sidebar's "Channels" row).
    pub fn show_channels(&mut self) {
        self.tab = Tab::Channels;
    }

    /// Open on the Remote section (the header's quick Remote popover).
    pub fn show_remote(&mut self) {
        self.tab = Tab::Remote;
    }

    /// Open on a section by name (`PUNIBOT_DEV_PAGE=settings:<name>`).
    pub fn show_tab_named(&mut self, name: &str) {
        // `providers:<text>` also fills the provider search.
        let (name, filter) = name.split_once(':').unwrap_or((name, ""));
        // `island:tab:2` opens one of the island's own sections.
        if name == "island" {
            self.filter.clear();
            self.open_island(filter);
            return;
        }
        self.filter = filter.to_string();
        self.tab = match name {
            "models" | "providers" => Tab::Providers,
            "channels" => Tab::Channels,
            "remote" => Tab::Remote,
            "mcp" => Tab::Mcp,
            "plugins" => Tab::Plugins,
            "api" => Tab::Api,
            "coding" => Tab::Coding,
            "voice" => Tab::Voice,
            "rules" => Tab::Rules,
            _ => Tab::General,
        };
    }

    pub fn on_channels(&self) -> bool {
        self.tab == Tab::Channels
    }

    pub fn on_island(&self) -> bool {
        self.tab == Tab::Island
    }

    /// How "Hey PUNI" is doing, for the Voice page.
    pub fn set_wake(&mut self, view: crate::voice_page::WakeView) {
        self.voice.wake = view;
    }

    pub fn show_page(&mut self, ui: &mut egui::Ui, t: &Tr, prefs: &mut Prefs, rt: &Runtime, state: &Arc<AppState>) -> Outcome {
        use crate::icons::Icon;
        let mut out = Outcome::default();
        let p = *crate::style::palette(ui);
        let rt_tr = crate::rules_page::RulesTr::get(&prefs.language);
        let rm_tr = crate::remote_page::RemoteTr::get(&prefs.language);
        let tabs = [
            (Tab::General, Icon::SLIDERS, t.general),
            (Tab::Providers, Icon::KEY, t.providers),
            (Tab::Rules, Icon::SHIELD_CHECK, rt_tr.nav),
            (Tab::Channels, Icon::MESSAGE, t.channels),
            (Tab::Remote, Icon::PAIRING, rm_tr.nav),
            (Tab::Mcp, Icon::PLUG, t.mcp),
            (Tab::Plugins, Icon::PACKAGE, t.plugins_tab),
            (Tab::Coding, Icon::CODE, t.coding_tab),
            (Tab::Voice, Icon::WAVEFORM, t.voice_tab),
            (Tab::Api, Icon::LAPTOP, t.api_tab),
        ];
        let full = ui.available_rect_before_wrap();
        // A small window or large text: the list keeps its icons only (the words
        // come up under the mouse), so that the section has room.
        let narrow = full.width() < 224.0 + 32.0 + 440.0;
        let nav_w = if narrow { 36.0 } else { 224.0 };
        let nav_rect = egui::Rect::from_min_size(full.min, egui::vec2(nav_w, full.height()));
        let content_rect = egui::Rect::from_min_max(egui::pos2(full.left() + nav_w + 32.0, full.top()), full.max);
        // The section list sits straight on the canvas (no panel of its own:
        // the app's sidebar is already one), with a hairline before the content.
        ui.painter().vline(full.left() + nav_w + 15.5, egui::Rangef::new(full.top() + 4.0, full.bottom()), egui::Stroke::new(1.0, p.border));
        let island_tabs = punibot_core::island::settings_tabs();
        let island_running = punibot_core::island::is_running();
        ui.scope_builder(egui::UiBuilder::new().max_rect(nav_rect).layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
            ui.add_space(6.0);
            if !narrow {
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    ui.label(crate::style::strong(t.settings, 15.0).color(p.fg));
                });
                ui.add_space(8.0);
            }
            let row = |ui: &mut egui::Ui, icon: Icon, label: &str, active: bool| {
                if narrow { crate::style::nav_row(ui, icon, "", active).on_hover_text(label) } else { crate::style::nav_row(ui, icon, label, active) }
            };
            // Room for the scroll bar once the island adds its sections to the list.
            ui.spacing_mut().scroll.floating_allocated_width = if narrow { 0.0 } else { 8.0 };
            egui::ScrollArea::vertical().id_salt("settings-nav").auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (tab, icon, label) in tabs {
                    if row(ui, icon, label, self.tab == tab).clicked() {
                        if tab == Tab::Providers && self.tab != Tab::Providers {
                            self.model_lists.lock().unwrap().retain(|_, l| matches!(l, ModelList::Ready(_)));
                        }
                        self.tab = tab;
                    }
                }
                // The island's own settings, one row per section it reports.
                if island_tabs.is_empty() || !island_running {
                    if row(ui, Icon::SPARKLES, t.island_nav, self.tab == Tab::Island).clicked() {
                        self.tab = Tab::Island;
                    }
                } else {
                    if narrow {
                        ui.add_space(8.0);
                    } else {
                        crate::style::caption(ui, t.island_nav);
                    }
                    for (i, it) in island_tabs.iter().enumerate() {
                        if i > 0 && !it.group.is_empty() {
                            ui.add_space(6.0);
                        }
                        let active = self.tab == Tab::Island && self.island_tab == it.id;
                        if row(ui, island_icon(&it.icon), &it.label, active).clicked() {
                            self.tab = Tab::Island;
                            self.island_tab = it.id.clone();
                        }
                    }
                }
                ui.add_space(8.0);
            });
        });
        if self.tab == Tab::Island {
            // Island sections save themselves: no title, Save or Close here,
            // the island's own window fills the content area.
            let current = island_tabs.iter().find(|it| it.id == self.island_tab).or(island_tabs.first());
            match current {
                Some(it) if island_running => {
                    self.island_tab = it.id.clone();
                    let area = egui::Rect::from_min_max(egui::pos2(content_rect.left() - 16.0, content_rect.top()), content_rect.max);
                    ui.allocate_rect(area, egui::Sense::hover());
                    out.island = Some((it.id.clone(), area));
                }
                _ => {
                    ui.scope_builder(egui::UiBuilder::new().max_rect(content_rect).layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
                        ui.add_space(8.0);
                        ui.label(crate::style::strong(t.island_nav, 18.0).color(p.fg));
                        ui.add_space(10.0);
                        let note = if island_running { t.island_starting } else { t.island_off };
                        ui.label(RichText::new(note).color(p.muted_fg));
                    });
                }
            }
            return out;
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(content_rect).layout(egui::Layout::top_down(egui::Align::Min)), |ui| {
            let width = ui.available_width().min(740.0);
            ui.set_max_width(width);
            let (icon, title) = tabs.iter().find(|(tab, ..)| *tab == self.tab).map(|(_, ic, l)| (*ic, *l)).unwrap_or((Icon::SLIDERS, ""));
            let sub = match self.tab {
                Tab::General => Some(t.settings_general_sub),
                Tab::Providers => Some(t.settings_providers_sub),
                Tab::Api => Some(t.settings_api_sub),
                Tab::Coding => Some(t.settings_coding_sub),
                Tab::Voice => Some(t.settings_voice_sub),
                Tab::Channels => Some(t.settings_channels_sub),
                Tab::Remote => Some(rm_tr.subtitle),
                Tab::Mcp => Some(t.settings_mcp_sub),
                Tab::Plugins => Some(t.settings_plugins_sub),
                Tab::Rules => Some(rt_tr.subtitle),
                Tab::Island => None,
            };
            ui.add_space(4.0);
            crate::style::page_header(ui, icon, title, sub, |_| {});
            let body_h = (ui.available_height() - 56.0).max(80.0);
            crate::style::scroll_gutter(ui);
            egui::ScrollArea::vertical().id_salt(("settings", self.tab as u8)).auto_shrink([false, false]).max_height(body_h).show(ui, |ui| {
                ui.set_max_width(width);
                match self.tab {
                    Tab::General => self.general(ui, t, prefs, &mut out, rt, state),
                    Tab::Providers => self.providers(ui, t, &prefs.language, rt, state),
                    Tab::Channels => self.channels.show(ui, t, rt, state, &mut self.cfg),
                    Tab::Remote => self.remote_page.show(ui, &prefs.language, rt, state, &mut self.remote),
                    Tab::Mcp => self.mcp.servers(ui, t, rt, state, &mut self.cfg),
                    Tab::Plugins => self.mcp.plugins(ui, t, rt, state, &self.cfg),
                    Tab::Api => self.api_page(ui, t),
                    Tab::Coding => self.coding.show(ui, t, rt, state, &mut self.cfg),
                    Tab::Voice => {
                        self.voice.show(ui, t, rt, state, &mut self.cfg);
                        out.speak_test = self.voice.test.take();
                        out.wake_action = self.voice.wake_action.take();
                    }
                    Tab::Rules => {
                        let vi = prefs.language == Lang::Vi;
                        self.rules_page.show(ui, rt_tr, vi, rt, state, &mut self.rules, &self.cfg);
                    }
                    Tab::Island => {}
                }
                ui.add_space(12.0);
            });
            let line = ui.available_rect_before_wrap();
            ui.painter().hline(line.x_range(), line.top(), egui::Stroke::new(1.0, p.border));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if crate::style::primary_button(ui, Some(Icon::CHECK), t.save).clicked() {
                    match self.save(rt, state, &prefs.language) {
                        Ok(()) => {
                            self.status = Some(t.saved.to_string());
                            out.config_saved = true;
                        }
                        Err(e) => self.status = Some(format!("{}: {e}", t.error)),
                    }
                }
                if crate::style::secondary_button(ui, Some(Icon::X), t.close).clicked() {
                    self.open = false;
                }
                if let Some(s) = &self.status {
                    ui.label(RichText::new(s).color(p.muted_fg));
                }
            });
        });
        out
    }

    /// Open one of the island's settings sections (`""`: the first one).
    pub fn open_island(&mut self, id: &str) {
        self.tab = Tab::Island;
        if !id.is_empty() {
            self.island_tab = id.to_string();
        }
    }

    fn general(&mut self, ui: &mut egui::Ui, t: &Tr, prefs: &mut Prefs, out: &mut Outcome, rt: &Runtime, state: &Arc<AppState>) {
        crate::style::section(ui, t.theme, None, None, |_| {}, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            crate::style::field_row(ui, t.language, |ui| {
                let mut langs = vec![(Lang::Vi, "Tiếng Việt".to_string()), (Lang::En, "English".to_string())];
                langs.extend(crate::i18n::custom_languages().into_iter().map(|(code, name)| (Lang::Custom(code), name)));
                let names: Vec<&str> = langs.iter().map(|(_, n)| n.as_str()).collect();
                let sel = langs.iter().position(|(l, _)| *l == prefs.language).unwrap_or(0);
                if let Some(i) = crate::style::segmented(ui, "general-lang", &names, sel) {
                    prefs.language = langs[i].0.clone();
                    out.look_changed = true;
                }
                if crate::style::row_action(ui, crate::icons::Icon::FILE_TEXT, t.lang_template, false).on_hover_text(t.lang_template_help).clicked() {
                    if let Ok(path) = crate::i18n::write_template(&crate::i18n::all_tables()) {
                        platform::open(&path.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
                    }
                }
            });
            crate::style::field_row(ui, t.theme, |ui| {
                let themes = [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark];
                let sel = themes.iter().position(|v| *v == prefs.theme).unwrap_or(0);
                if let Some(i) = crate::style::segmented(ui, "general-theme", &[t.theme_system, t.theme_light, t.theme_dark], sel) {
                    prefs.theme = themes[i];
                    let _ = punibot_core::theme::set_mode(None, match prefs.theme {
                        ThemeChoice::System => "system",
                        ThemeChoice::Light => "light",
                        ThemeChoice::Dark => "dark",
                    });
                    out.look_changed = true;
                }
            });
            {
                let presets = punibot_core::theme::list_themes();
                let active = presets
                    .iter()
                    .find(|th| th.active)
                    .or_else(|| presets.iter().find(|th| th.id == "default"))
                    .or_else(|| presets.first());
                let p = crate::style::palette(ui);
                let mut apply_id: Option<String> = None;
                let mut delete_id: Option<String> = None;
                let mut do_reset = false;
                crate::style::field_row(ui, t.theme_preset, |ui| {
                    // Right-to-left row: add the rightmost control first.
                    if let Some(act) = active {
                        if !act.builtin
                            && crate::style::row_action(ui, crate::icons::Icon::TRASH, t.theme_delete, true).clicked()
                        {
                            delete_id = Some(act.id.clone());
                        }
                        if act.id != "default"
                            && crate::style::row_action(ui, crate::icons::Icon::ROTATE, t.theme_reset, false).clicked()
                        {
                            do_reset = true;
                        }
                    }
                    let selected_label = active.map(|a| a.label.as_str()).unwrap_or("Default");
                    let badge_font = egui::FontId::proportional(10.5);
                    let row_font = egui::FontId::proportional(13.0);
                    let badge_w = ui.painter().layout_no_wrap(t.theme_custom_badge.to_string(), badge_font.clone(), p.accent).size().x + 12.0;
                    let max_row_w = presets
                        .iter()
                        .map(|item| {
                            let lw = ui.painter().layout_no_wrap(item.label.clone(), row_font.clone(), p.fg).size().x;
                            let extra = if item.builtin { 0.0 } else { badge_w + 8.0 };
                            52.0 + lw + extra + 34.0
                        })
                        .fold(240.0f32, f32::max);
                    crate::style::combo("general-theme-preset")
                        .selected_text(selected_label)
                        .width(200.0)
                        .height(340.0)
                        .show_ui(ui, |ui| {
                            let row_w = max_row_w;
                            for item in &presets {
                                let (rect, resp) = ui.allocate_exact_size(egui::vec2(row_w, 32.0), egui::Sense::click());
                                let ht = crate::style::hover_t(ui, &resp);
                                if ht > 0.0 {
                                    ui.painter().rect_filled(rect, 7.0, crate::style::mix(egui::Color32::TRANSPARENT, p.sidebar_hover, ht));
                                }
                                let cy = rect.center().y;
                                for (idx, [r, g, b]) in item.swatches.iter().enumerate() {
                                    let c = egui::pos2(rect.left() + 14.0 + idx as f32 * 12.0, cy);
                                    ui.painter().circle_filled(c, 5.0, egui::Color32::from_rgb(*r, *g, *b));
                                    ui.painter().circle_stroke(c, 5.0, egui::Stroke::new(0.8, p.border_strong));
                                }
                                let font = if item.active {
                                    egui::FontId::new(13.0, crate::style::sb())
                                } else {
                                    row_font.clone()
                                };
                                let fg = if item.active { p.fg } else { crate::style::mix(p.body, p.fg, ht) };
                                let galley = ui.painter().layout_no_wrap(item.label.clone(), font, fg);
                                let tx = rect.left() + 52.0;
                                let tw = galley.size().x;
                                ui.painter().galley(egui::pos2(tx, cy - galley.size().y / 2.0), galley, fg);
                                if !item.builtin {
                                    let bg_galley = ui.painter().layout_no_wrap(t.theme_custom_badge.to_string(), badge_font.clone(), p.accent);
                                    let br = egui::Rect::from_min_size(
                                        egui::pos2(tx + tw + 8.0, cy - 9.0),
                                        egui::vec2(bg_galley.size().x + 12.0, 18.0),
                                    );
                                    ui.painter().rect_filled(br, 9.0, p.accent_soft);
                                    ui.painter().galley(egui::pos2(br.center().x - bg_galley.size().x / 2.0, br.center().y - bg_galley.size().y / 2.0), bg_galley, p.accent);
                                }
                                if item.active {
                                    crate::icons::paint(
                                        ui.painter(),
                                        egui::Rect::from_center_size(egui::pos2(rect.right() - 16.0, cy), egui::vec2(16.0, 16.0)),
                                        crate::icons::Icon::CHECK,
                                        p.accent,
                                    );
                                }
                                let resp = if item.description.is_empty() { resp } else { resp.on_hover_text(&item.description) };
                                if resp.clicked() && !item.active {
                                    apply_id = Some(item.id.clone());
                                }
                            }
                        });
                    if let Some(act) = active {
                        let (sr, _) = ui.allocate_exact_size(egui::vec2(38.0, 20.0), egui::Sense::hover());
                        let cy = sr.center().y;
                        for (idx, [r, g, b]) in act.swatches.iter().enumerate() {
                            let c = egui::pos2(sr.left() + 7.0 + idx as f32 * 12.0, cy);
                            ui.painter().circle_filled(c, 5.0, egui::Color32::from_rgb(*r, *g, *b));
                            ui.painter().circle_stroke(c, 5.0, egui::Stroke::new(0.8, p.border_strong));
                        }
                    }
                });
                ui.add(egui::Label::new(RichText::new(t.theme_preset_help).size(12.0).color(p.muted_fg)).wrap());
                if let Some(id) = apply_id {
                    let _ = punibot_core::theme::apply_theme(Some(state.as_ref()), &id, None);
                } else if let Some(id) = delete_id {
                    let _ = punibot_core::theme::delete_theme(Some(state.as_ref()), &id);
                } else if do_reset {
                    let _ = punibot_core::theme::reset(Some(state.as_ref()));
                }
            }
            crate::style::field_row(ui, t.text_size, |ui| {
                if crate::style::slider(ui, &mut prefs.font_scale, 0.8..=1.6, 0.05, Some(2)).drag_stopped() {
                    out.look_changed = true;
                }
            });
            crate::style::field_row(ui, t.background, |ui| {
                if prefs.background_image.is_some() {
                    if crate::style::row_action(ui, crate::icons::Icon::X, t.remove, false).clicked() {
                        prefs.background_image = None;
                        prefs.save();
                    }
                    if crate::style::slider(ui, &mut prefs.background_opacity, 0.03..=0.6, 0.0, None).on_hover_text(t.background_opacity).drag_stopped() {
                        prefs.save();
                    }
                }
                if crate::style::row_action(ui, crate::icons::Icon::IMAGE, t.choose_image, false).clicked() {
                    if let Some(f) = rfd::FileDialog::new().add_filter("image", &["png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff"]).pick_file() {
                        prefs.background_image = Some(f.to_string_lossy().to_string());
                        prefs.save();
                    }
                }
            });
            if crate::style::toggle_row(ui, &mut prefs.show_reasoning, t.show_reasoning).changed() {
                out.look_changed = true;
            }
            if crate::style::toggle_row(ui, &mut prefs.notify_on_done, t.notify_on_done).changed() {
                prefs.save();
            }
            if crate::style::toggle_row(ui, &mut prefs.mascot_enabled, t.mascot_show).changed() {
                prefs.save();
            }
            if prefs.mascot_enabled {
                if crate::style::toggle_row(ui, &mut prefs.mascot_desktop_mode, t.mascot_desktop_mode).changed() {
                    prefs.save();
                }
                // The desktop pet failed and she went back into the app: why, "Try again", "Open log".
                if crate::mascot::pet_failure_note(ui, t, prefs) {
                    prefs.save();
                }
                if prefs.mascot_desktop_mode
                    && crate::style::toggle_row(ui, &mut prefs.mascot_click_through, t.mascot_click_through).changed()
                {
                    prefs.save();
                }
                ui.horizontal(|ui| {
                    ui.add_space(42.0);
                    ui.label(RichText::new(t.mascot_scale).size(12.5).color(crate::style::palette(ui).muted_fg));
                    if crate::style::slider(ui, &mut prefs.mascot_scale, 0.55..=3.00, 0.05, None).drag_stopped() {
                        prefs.save();
                    }
                    ui.label(RichText::new(format!("{}%", (prefs.mascot_scale * 100.0).round() as i32)).size(12.0).weak());
                    if crate::style::secondary_button(ui, Some(crate::icons::Icon::ROTATE), t.mascot_reset_all).clicked() {
                        prefs.mascot_scale = 1.0;
                        prefs.mascot_desktop_pos = None;
                        prefs.mascot_click_through = false;
                        prefs.save();
                    }
                });
            }
            if prefs.mascot_enabled && crate::mascot::outfit_picker(ui, t, prefs) {
                prefs.save();
            }
            ui.label(RichText::new(t.mascot_help).small().weak());
        });

        crate::style::section(ui, t.startup_section, None, None, |_| {}, |ui| {
            let mut autostart = platform::autostart_enabled();
            if crate::style::toggle_row(ui, &mut autostart, t.autostart).changed() {
                let _ = platform::set_autostart(autostart);
                out.autostart_changed = true;
            }
            ui.label(RichText::new(t.autostart_help).small().weak());
        });

        crate::style::section(ui, t.island_nav, None, None, |_| {}, |ui| {
            // The Dynamic Island: applied at once (like autostart), non-blocking check.
            let live_on = state
                .config
                .try_read()
                .map(|c| punibot_core::island::enabled(&c))
                .unwrap_or_else(|_| punibot_core::island::enabled(&self.cfg));
            let mut island_on = live_on;
            if crate::style::toggle_row(ui, &mut island_on, t.island_enable).changed() {
                punibot_core::island::set_enabled(&mut self.cfg, island_on);
                let st = state.clone();
                rt.spawn(async move {
                    {
                        let mut c = st.config.write().await;
                        punibot_core::island::set_enabled(&mut c, island_on);
                        let _ = punibot_core::config::save_config(&c);
                    }
                    punibot_core::island::sync(&st).await;
                });
            }
            if live_on {
                if let Some(e) = punibot_core::island::last_error() {
                    let p = crate::style::palette(ui);
                    ui.horizontal(|ui| {
                        crate::icons::show(ui, crate::icons::Icon::ALERT, 16.0, p.warn);
                        ui.add(egui::Label::new(RichText::new(e).size(12.5).color(p.warn)).wrap());
                    });
                }
            }
            ui.label(RichText::new(t.island_help).small().weak());
        });

        crate::style::section(ui, t.memory_section, None, None, |_| {}, |ui| {
            let d = &mut self.cfg.agents.defaults;
            crate::style::toggle_row(ui, &mut d.memory_review, t.memory_review);
            ui.label(RichText::new(t.memory_review_help).small().weak());
            ui.add_space(6.0);
            crate::style::toggle_row(ui, &mut d.dream.enabled, t.memory_dream);
            if d.dream.enabled {
                crate::style::field_row(ui, t.memory_dream_every, |ui| {
                    ui.add(egui::DragValue::new(&mut d.dream.interval_hours).range(1..=720));
                });
            }
            ui.label(RichText::new(t.memory_dream_help).small().weak());
        });

        crate::style::section(ui, t.default_workspace, None, None, |_| {}, |ui| {
            let d = &mut self.cfg.agents.defaults;
            ui.horizontal_wrapped(|ui| {
                ui.add(crate::style::line_edit(&mut d.project_folder).hint_text(d.workspace.clone()).desired_width(crate::style::fit(ui, 360.0)));
                if ui.button(t.choose_folder).clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        d.project_folder = punibot_core::workspaces::clean_win_path(&dir);
                    }
                }
            });
            ui.label(RichText::new(t.default_workspace_help).small().weak());
            ui.add_space(4.0);
            crate::style::toggle_row(ui, &mut self.cfg.tools.restrict_to_workspace, t.restrict_default);
            crate::style::toggle_row(ui, &mut self.cfg.tools.exec.enable, t.shell_enabled);

            ui.add_space(10.0);
            ui.label(RichText::new(t.proxy).family(crate::style::sb()));
            ui.add(crate::style::line_edit(&mut self.proxy).hint_text("http://127.0.0.1:7890 · socks5://…").desired_width(crate::style::fit(ui, 360.0)));
            ui.label(RichText::new(t.proxy_help).small().weak());

            ui.add_space(10.0);
            let own = &self.cfg.agents.defaults.workspace;
            ui.add(egui::Label::new(RichText::new(format!("{}: {own}", t.own_folder)).color(crate::style::palette(ui).muted_fg)).truncate()).on_hover_text(own.as_str());
            ui.label(RichText::new(t.own_folder_help).small().weak());

            ui.add_space(10.0);
            let data = punibot_core::config::data_dir();
            ui.horizontal(|ui| {
                if crate::style::pill_with(ui, Some(crate::icons::Icon::FOLDER), t.open_folder, true, false).clicked() {
                    platform::open(&data.to_string_lossy());
                }
                let shown = format!("{}: {}", t.data_folder, data.display());
                ui.add(egui::Label::new(RichText::new(shown).color(crate::style::palette(ui).muted_fg)).truncate()).on_hover_text(data.display().to_string());
            });
            let warnings = punibot_core::config::LOAD_WARNINGS.lock().unwrap().clone();
            if !warnings.is_empty() {
                let p = crate::style::palette(ui);
                ui.label(RichText::new(t.config_warnings.replace("{x}", &warnings.join(", "))).small().color(p.warn));
            }
            ui.add_space(6.0);
            self.import_section(ui, t, rt, state);
        });
    }

    /// Bring providers, channels, MCP servers, … over from nanobot's config.
    fn import_section(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>) {
        use punibot_core::config::{import_from_nanobot, nanobot_config_path, preview_nanobot_import, save_config_with_backup};
        let path = nanobot_config_path();
        crate::style::collapsing(RichText::new(t.import_nanobot).family(crate::style::sb())).id_salt("import-nanobot").show(ui, |ui| {
            if !path.is_file() {
                ui.label(RichText::new(t.import_none.replace("{path}", &path.display().to_string())).weak());
                return;
            }
            ui.label(RichText::new(path.display().to_string()).small().weak());
            if self.import_preview.is_none() {
                self.import_preview = Some(preview_nanobot_import(&path));
            }
            match self.import_preview.as_ref().unwrap() {
                Err(e) => {
                    ui.label(RichText::new(format!("{}: {e}", t.error)).small());
                }
                Ok(pv) => {
                    let list = |v: &Vec<String>| if v.is_empty() { "—".to_string() } else { v.join(", ") };
                    let c = &mut self.import_choice;
                    crate::style::check(ui, &mut c.models, format!("{} ({}; {} {}; {})", t.import_models, list(&pv.providers), t.model, pv.model, list(&pv.presets)));
                    crate::style::check(ui, &mut c.channels, format!("{} ({})", t.channels, list(&pv.channels)));
                    crate::style::check(ui, &mut c.mcp, format!("MCP ({})", list(&pv.mcp_servers)));
                    crate::style::check(ui, &mut c.tools, t.import_tools);
                    crate::style::check(ui, &mut c.workspace, format!("{} ({})", t.import_workspace, pv.workspace));
                    ui.label(RichText::new(t.import_help).small().weak());
                    if ui.button(RichText::new(t.import_run).family(crate::style::sb())).clicked() {
                        let choice = self.import_choice;
                        let res = rt.block_on(async {
                            let mut live = state.config.write().await;
                            let next = import_from_nanobot(&path, &live, choice)?;
                            let backup = save_config_with_backup(&next).map_err(|e| e.to_string())?;
                            *live = next.clone();
                            Ok::<_, String>((next, backup))
                        });
                        match res {
                            Ok((next, backup)) => {
                                self.cfg = next.clone();
                                *self = SettingsWindow { tab: self.tab, ..SettingsWindow::new(next.clone()) };
                                let st = state.clone();
                                rt.spawn(async move {
                                    st.mcp.sync_from_config(&st.http, &next).await;
                                    st.channels.sync_all(&st, &next).await;
                                    punibot_core::gemini_api::sync(&st).await;
                                });
                                self.import_msg = Some(t.import_done.replace("{path}", &backup.display().to_string()));
                            }
                            Err(e) => self.import_msg = Some(format!("{}: {e}", t.error)),
                        }
                    }
                }
            }
            if let Some(m) = &self.import_msg {
                ui.add(egui::Label::new(RichText::new(m).small()).selectable(true));
            }
        });
    }

    /// The config with the provider forms' unsaved edits, for fetching
    /// model lists with keys typed but not saved yet.
    fn effective_cfg(&self) -> Config {
        let mut cfg = self.cfg.clone();
        for (name, edit) in &self.providers {
            if let Ok(p) = edit.to_config(name) {
                if edit.is_set() || find_provider_spec(name).is_none() {
                    cfg.providers.insert(name.clone(), p);
                }
            }
        }
        cfg
    }

    /// Providers set up by the user: a key or address, or a key in the
    /// environment.
    fn configured_providers(&self) -> HashSet<String> {
        let mut out: HashSet<String> = self.providers.iter().filter(|(_, e)| e.is_set()).map(|(n, _)| n.clone()).collect();
        for s in PROVIDER_SPECS.iter() {
            if !s.env_key.is_empty() && std::env::var(s.env_key).is_ok_and(|v| !v.trim().is_empty()) {
                out.insert(s.name.to_string());
            }
        }
        out
    }

    /// The top of the Providers page: which model chats run on unless they
    /// pick another, and the one for small jobs.
    fn main_models_section(&mut self, ui: &mut egui::Ui, t: &Tr, eff: &Config) {
        let choices = punibot_core::config::model_choices(eff);
        let p = *crate::style::palette(ui);
        crate::style::section(ui, t.models_section, Some(choices.len()), Some(t.models_section_help), |_| {}, |ui| {
            if choices.is_empty() {
                ui.label(RichText::new(t.provider_no_models).size(12.5).color(p.muted_fg));
                return;
            }
            let label_of = |name: &str| {
                choices.iter().find(|c| c.name == name).map(|c| format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)))
            };
            ui.spacing_mut().item_spacing.y = 2.0;
            let mut main = punibot_core::config::main_model(&self.cfg);
            crate::style::field_row(ui, t.main_model, |ui| {
                let label = main.as_deref().and_then(label_of).unwrap_or_else(|| self.cfg.agents.defaults.model.clone());
                crate::style::combo("main-model").selected_text(label).width((ui.available_width() * 0.62).min(300.0)).height(380.0).show_ui(ui, |ui| {
                    for c in &choices {
                        crate::style::menu_value(ui, &mut main, Some(c.name.clone()), format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)));
                    }
                });
            });
            if let Some(name) = main.filter(|n| punibot_core::config::main_model(&self.cfg).as_deref() != Some(n.as_str())) {
                punibot_core::config::set_main_model(&mut self.cfg, &name);
            }
            crate::style::row_rule(ui);
            let d = &mut self.cfg.agents.defaults;
            crate::style::field_row(ui, t.utility_model, |ui| {
                let label = label_of(&d.utility_model).unwrap_or_else(|| t.utility_model_same.to_string());
                crate::style::combo("utility-model").selected_text(label).width((ui.available_width() * 0.62).min(300.0)).height(380.0).show_ui(ui, |ui| {
                    crate::style::menu_value(ui, &mut d.utility_model, String::new(), t.utility_model_same);
                    for c in &choices {
                        crate::style::menu_value(ui, &mut d.utility_model, c.name.clone(), format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)));
                    }
                });
            });
            ui.add(egui::Label::new(RichText::new(t.utility_model_help).size(12.0).color(p.muted_fg)).wrap());
        });
    }

    fn oauth_row(&mut self, ui: &mut egui::Ui, t: &Tr, name: &str, rt: &Runtime, state: &Arc<AppState>) {
        use crate::icons::Icon;
        if name == "xai_grok" {
            ui.label(RichText::new(t.oauth_unsupported).weak());
            return;
        }
        let p = *crate::style::palette(ui);
        let signed = punibot_core::oauth::signed_in(name);
        let account = punibot_core::oauth::account_label(name);
        let login = self.login.clone();
        let ctx = ui.ctx().clone();
        let key = name.to_string();
        let set = move |msg: String| {
            login.lock().unwrap().insert(key.clone(), msg);
            ctx.request_repaint();
        };
        if name == "chatgpt" {
            ui.add(egui::Label::new(RichText::new(t.chatgpt_plan_help).size(12.5).color(p.muted_fg)).wrap());
            ui.add_space(4.0);
        }
        ui.horizontal(|ui| {
            let status = match (signed, name) {
                (true, "chatgpt") if punibot_core::oauth_chatgpt::plan_enabled() => t.chatgpt_using_plan.to_string(),
                (true, _) if !account.is_empty() => format!("{}: {account}", t.signed_in),
                (true, _) => t.signed_in.to_string(),
                (false, _) => t.not_signed_in.to_string(),
            };
            ui.label(status);
            if signed {
                if name == "chatgpt" && ui.link(t.chatgpt_manage_usage).clicked() {
                    platform::open(punibot_core::oauth_chatgpt::USAGE_URL);
                }
                if ui.button(t.sign_out).clicked() {
                    let (http, set, name) = (state.http.clone(), set.clone(), name.to_string());
                    let done = t.signed_out.to_string();
                    match name.as_str() {
                        "chatgpt" => {
                            rt.spawn(async move {
                                match punibot_core::oauth_chatgpt::logout(&http).await {
                                    Ok(()) => set(done),
                                    Err(e) => set(e),
                                }
                            });
                        }
                        "aizen" => {
                            rt.spawn(async move {
                                punibot_core::oauth_aizen::logout(&http).await;
                                set(done);
                            });
                        }
                        n => {
                            punibot_core::oauth::logout(n);
                            set(done);
                        }
                    }
                }
                return;
            }
            let label = match name {
                "chatgpt" => t.chatgpt_continue,
                "aizen" => t.aizen_pair,
                _ => t.sign_in,
            };
            let primary = crate::style::primary_button(ui, Some(Icon::IMPORT), label).clicked();
            let device = name == "openai_codex" && crate::style::secondary_button(ui, None, t.codex_device).on_hover_text(t.codex_device_hint).clicked();
            if !(primary || device) {
                return;
            }
            let http = state.http.clone();
            set(t.signing_in.to_string());
            let (wait_code, done, failed) = (t.enter_code.to_string(), t.signed_in.to_string(), t.error.to_string());
            match (name, device) {
                ("github_copilot", _) => {
                    rt.spawn(async move {
                        match punibot_core::oauth::copilot_device_start(&http).await {
                            Ok(dc) => {
                                platform::open(&dc.verification_uri);
                                set(wait_code.replace("{url}", &dc.verification_uri).replace("{code}", &dc.user_code));
                                match punibot_core::oauth::copilot_device_finish(&http, &dc).await {
                                    Ok(()) => set(done),
                                    Err(e) => set(format!("{failed}: {e}")),
                                }
                            }
                            Err(e) => set(format!("{failed}: {e}")),
                        }
                    });
                }
                ("openai_codex", true) => {
                    rt.spawn(async move {
                        match punibot_core::oauth::codex_device_start(&http).await {
                            Ok(dc) => {
                                platform::open(&dc.verification_uri);
                                set(wait_code.replace("{url}", &dc.verification_uri).replace("{code}", &dc.user_code));
                                match punibot_core::oauth::codex_device_finish(&http, &dc).await {
                                    Ok(()) => set(done),
                                    Err(e) => set(format!("{failed}: {e}")),
                                }
                            }
                            Err(e) => set(format!("{failed}: {e}")),
                        }
                    });
                }
                ("chatgpt", _) => {
                    rt.spawn(async move {
                        match punibot_core::oauth_chatgpt::login(&http, platform::open).await {
                            Ok(summary) => set(summary),
                            Err(e) => set(format!("{failed}: {e}")),
                        }
                    });
                }
                ("aizen", _) => {
                    rt.spawn(async move {
                        match punibot_core::oauth_aizen::start(&http).await {
                            Ok(pairing) => {
                                platform::open(&pairing.link);
                                set(wait_code.replace("{url}", &pairing.verification_uri).replace("{code}", &pairing.user_code));
                                match punibot_core::oauth_aizen::finish(&http, &pairing).await {
                                    Ok(summary) => set(summary),
                                    Err(e) => set(format!("{failed}: {e}")),
                                }
                            }
                            Err(e) => set(format!("{failed}: {e}")),
                        }
                    });
                }
                _ => {
                    rt.spawn(async move {
                        match punibot_core::oauth::codex_login(&http, platform::open).await {
                            Ok(()) => set(done),
                            Err(e) => set(format!("{failed}: {e}")),
                        }
                    });
                }
            }
        });
        if let Some(msg) = self.login.lock().unwrap().get(name) {
            ui.add(egui::Label::new(RichText::new(msg).small()).selectable(true).wrap());
        }
        // Signed in, its models are right below.
        if !signed {
            ui.label(RichText::new(t.oauth_model_hint).small().weak());
        }
    }

    /// The local API server in front of Gemini Web.
    fn api_page(&mut self, ui: &mut egui::Ui, t: &Tr) {
        use crate::icons::Icon;
        let p = *crate::style::palette(ui);
        let status = punibot_core::gemini_api::status();
        if self.api.enabled || status.running.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(800));
        }
        let has_cookie = self.providers.get("gemini_web").is_some_and(|e| !e.key.trim().is_empty());
        let api_base_url = self.api.base_url();
        crate::style::section(ui, t.api_tab, None, None, |ui| {
            let (fg, bg, text) = match (&status.running, &status.error) {
                (Some(addr), _) => (p.ok, p.ok.gamma_multiply(0.14), t.api_running.replace("{addr}", &format!("http://{addr}"))),
                (None, Some(e)) => (p.danger, p.danger_bg, t.api_failed.replace("{e}", e)),
                _ => (p.muted_fg, p.secondary, t.api_stopped.to_string()),
            };
            if status.running.is_some() && crate::style::icon_button(ui, Icon::COPY, t.api_copy).clicked() {
                ui.ctx().copy_text(format!("{api_base_url}/v1"));
            }
            crate::style::badge(ui, &text, fg, bg);
        }, |ui| {
            crate::style::toggle_row(ui, &mut self.api.enabled, t.api_enable);
            if !has_cookie {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    crate::icons::show(ui, Icon::ALERT, 16.0, p.warn);
                    ui.add(egui::Label::new(RichText::new(t.api_need_cookie).size(12.5).color(p.warn)).wrap());
                });
            }
            ui.add_space(10.0);
            egui::Grid::new("api-server").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
                ui.label(t.api_host);
                ui.add(crate::style::line_edit(&mut self.api.host).hint_text("127.0.0.1").desired_width(crate::style::fit(ui, 200.0)));
                ui.end_row();
                ui.label(t.api_port);
                ui.add(crate::style::line_edit(&mut self.api_port).hint_text("4981").desired_width(90.0));
                ui.end_row();
                for (label, hint, value) in [(t.api_key_label, t.api_key_hint, &mut self.api.api_key), (t.api_admin_key, t.api_admin_hint, &mut self.api.admin_key)] {
                    ui.label(label);
                    ui.horizontal_wrapped(|ui| {
                        ui.add(crate::style::line_edit(value).password(true).hint_text(hint).desired_width(crate::style::fit(ui, 300.0)));
                        if crate::style::pill_with(ui, Some(Icon::KEY), t.api_generate, true, false).clicked() {
                            *value = punibot_core::gemini_api::new_key();
                        }
                        if !value.is_empty() && crate::style::icon_button(ui, Icon::COPY, t.api_copy).clicked() {
                            ui.ctx().copy_text(value.clone());
                        }
                    });
                    ui.end_row();
                }
                ui.label(t.api_rate);
                ui.horizontal_wrapped(|ui| {
                    ui.add(egui::DragValue::new(&mut self.api.rate_limit).range(0..=100_000));
                    ui.label(RichText::new(t.api_rate_hint).size(12.5).color(p.muted_fg));
                });
                ui.end_row();
                ui.label(t.api_video_timeout);
                ui.add(egui::DragValue::new(&mut self.api.video_timeout_minutes).range(1..=60));
                ui.end_row();
            });
            if self.api.host.trim() != "127.0.0.1" && self.api.host.trim() != "localhost" && self.api.host.trim() != "::1" {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    crate::icons::show(ui, Icon::ALERT, 16.0, p.warn);
                    ui.add(egui::Label::new(RichText::new(t.api_lan_warning).size(12.5).color(p.warn)).wrap());
                });
            }
        });
        let base = format!("http://{}:{}", if self.api.host.trim() == "0.0.0.0" { "127.0.0.1" } else { self.api.host.trim() }, self.api_port.trim());
        let rows = [
            ("OpenAI", format!("{base}/v1"), "chat/completions · images/generations · audio/speech · videos"),
            ("Claude", base.clone(), "/v1/messages · /v1/messages/count_tokens"),
            ("Gemini", format!("{base}/v1beta"), ":generateContent · :streamGenerateContent · :predictLongRunning"),
            ("Deep research", format!("{base}/gemini/v1beta/deepresearch"), "/stream · /interactions"),
            ("Admin", format!("{base}/admin/cookies"), "GET · POST {\"cookies\": \"…\"}"),
        ];
        crate::style::section(ui, t.api_endpoints, None, Some(t.api_help), |_| {}, |ui| {
            egui::Grid::new("api-endpoints").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                for (name, url, what) in rows {
                    ui.label(RichText::new(name).family(crate::style::sb()));
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(&url).monospace().size(12.5));
                            if crate::style::icon_button(ui, Icon::COPY, t.api_copy).clicked() {
                                ui.ctx().copy_text(url.clone());
                            }
                        });
                        ui.add(egui::Label::new(RichText::new(what).size(12.0).color(p.muted_fg)).wrap());
                    });
                    ui.end_row();
                }
            });
        });
    }

    /// Gemini Web: the browser's Cookie header and the Google account slot.
    fn gemini_web_form(ui: &mut egui::Ui, t: &Tr, edit: &mut ProviderEdit) {
        let p = *crate::style::palette(ui);
        egui::Grid::new("prov-gemini-web").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            ui.label(t.gw_cookie);
            ui.horizontal_wrapped(|ui| {
                ui.add(crate::style::line_edit(&mut edit.key).password(true).hint_text("__Secure-1PSID=…; __Secure-1PSIDTS=…").desired_width(crate::style::fit(ui, 280.0)));
                if crate::style::pill_with(ui, Some(crate::icons::Icon::IMPORT), t.gw_import, true, false).on_hover_text(t.gw_import_help).clicked() {
                    if let Some(path) = rfd::FileDialog::new().add_filter(t.gw_import_filter, &["txt", "json", "cookies", "log"]).add_filter("*", &["*"]).pick_file() {
                        edit.import = Some(match std::fs::read(&path) {
                            Ok(bytes) => punibot_core::gemini_web::cookie_header_from_file(&String::from_utf8_lossy(&bytes)),
                            Err(e) => Err(e.to_string()),
                        });
                    }
                }
            });
            ui.end_row();
            ui.label(t.gw_account);
            let mut slot = edit.extra.get("authUser").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default();
            if ui.add(crate::style::line_edit(&mut slot).hint_text(t.gw_account_hint).desired_width(crate::style::fit(ui, 200.0))).changed() {
                let slot = slot.trim().to_string();
                if slot.is_empty() {
                    edit.extra.remove("authUser");
                } else {
                    edit.extra.insert("authUser".into(), Value::String(slot));
                }
            }
            ui.end_row();
        });
        crate::style::check(ui, &mut edit.use_proxy, t.use_proxy);
        if let Some((note, ok)) = &edit.import_note {
            ui.horizontal(|ui| {
                crate::icons::show(ui, if *ok { crate::icons::Icon::CHECK } else { crate::icons::Icon::ALERT }, 16.0, if *ok { p.ok } else { p.danger });
                ui.add(egui::Label::new(RichText::new(note).size(12.5).color(if *ok { p.ok } else { p.danger })).wrap());
            });
        }
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(t.gw_help).size(12.5).color(p.muted_fg)).wrap());
        ui.add(egui::Label::new(RichText::new(t.gw_warning).size(12.5).color(p.warn)).wrap());
    }

    fn provider_form(ui: &mut egui::Ui, t: &Tr, name: &str, edit: &mut ProviderEdit) {
        let spec = find_provider_spec(name);
        if spec.is_some_and(|s| s.backend == "gemini_web") {
            return Self::gemini_web_form(ui, t, edit);
        }
        let local = spec.is_some_and(|s| s.is_local);
        let bedrock = spec.is_some_and(|s| s.backend == "bedrock");
        egui::Grid::new(("prov", name)).num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            if !local || spec.is_some_and(|s| !s.env_key.is_empty()) {
                ui.label(if bedrock { t.bedrock_key } else { t.api_key });
                ui.add(crate::style::line_edit(&mut edit.key).password(true).desired_width(crate::style::fit(ui, 320.0)));
                ui.end_row();
            }
            ui.label(t.api_base);
            let hint = spec.map(|s| s.default_api_base).filter(|b| !b.is_empty()).unwrap_or(t.api_base_hint);
            ui.add(crate::style::line_edit(&mut edit.base).hint_text(hint).desired_width(crate::style::fit(ui, 320.0)));
            ui.end_row();
            if bedrock {
                ui.label(t.region);
                ui.add(crate::style::line_edit(&mut edit.region).hint_text("us-east-1").desired_width(crate::style::fit(ui, 160.0)));
                ui.end_row();
                ui.label(t.aws_profile);
                ui.add(crate::style::line_edit(&mut edit.profile).hint_text("default").desired_width(crate::style::fit(ui, 160.0)));
                ui.end_row();
            }
        });
        crate::style::check(ui, &mut edit.use_proxy, t.use_proxy);
        crate::style::collapsing(t.advanced).id_salt(("adv", name)).show(ui, |ui| {
            egui::Grid::new(("prov-adv", name)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                let configurable = spec.is_none_or(|s| s.request_apis.len() > 1 && s.backend == "openai_compat");
                if configurable {
                    ui.label(t.api_format);
                    let label = APIS.iter().find(|(k, _)| *k == edit.api).map(|(_, l)| *l).unwrap_or(t.auto);
                    crate::style::combo(("api", name)).selected_text(label).show_ui(ui, |ui| {
                        crate::style::menu_value(ui, &mut edit.api, String::new(), t.auto);
                        for (k, l) in APIS {
                            if *k != "anthropic_messages" || spec.is_none_or(|s| s.request_apis.contains(k)) {
                                crate::style::menu_value(ui, &mut edit.api, k.to_string(), *l);
                            }
                        }
                    });
                    ui.end_row();
                    ui.label(t.thinking_style);
                    let label = if edit.thinking_style.is_empty() { t.auto.to_string() } else { edit.thinking_style.clone() };
                    crate::style::combo(("think", name)).selected_text(label).show_ui(ui, |ui| {
                        crate::style::menu_value(ui, &mut edit.thinking_style, String::new(), t.auto);
                        for s in THINKING_STYLES {
                            crate::style::menu_value(ui, &mut edit.thinking_style, s.to_string(), *s);
                        }
                    });
                    ui.end_row();
                }
                for (label, value, hint) in [
                    ("extraHeaders", &mut edit.headers, "{\"X-Header\": \"value\"}"),
                    ("extraQuery", &mut edit.query, "{\"api-version\": \"2025-04-01\"}"),
                    ("extraBody", &mut edit.body, "{\"top_p\": 0.9}"),
                ] {
                    ui.label(label);
                    ui.add(egui::TextEdit::multiline(value).code_editor().hint_text(hint).desired_rows(2).desired_width(crate::style::fit(ui, 320.0)));
                    ui.end_row();
                }
            });
        });
    }

    /// A provider can be used: a key or address, a key in the environment, or a sign-in.
    fn provider_is_ready(&self, spec: Option<&ProviderSpec>, name: &str) -> bool {
        match spec {
            Some(s) if s.is_oauth => punibot_core::oauth::signed_in(name),
            Some(s) => self.providers.get(name).is_some_and(ProviderEdit::is_set) || !s.env_key.is_empty() && std::env::var(s.env_key).is_ok_and(|v| !v.trim().is_empty()),
            None => self.providers.get(name).is_some_and(ProviderEdit::is_set),
        }
    }

    fn providers(&mut self, ui: &mut egui::Ui, t: &Tr, lang: &Lang, rt: &Runtime, state: &Arc<AppState>) {
        let eff = Arc::new(self.effective_cfg());
        self.main_models_section(ui, t, &eff);
        crate::style::search_input(ui, "providers-search", &mut self.filter, t.search_providers, ui.available_width());
        ui.add_space(10.0);
        let needle = self.filter.trim().to_lowercase();
        let matches = |name: &str, label: &str| needle.is_empty() || name.contains(&needle) || label.to_lowercase().contains(&needle);
        let configured = self.configured_providers();
        let mut actions: Vec<ModelAction> = Vec::new();
        let count_of = |cfg: &Config, provider: &str| {
            cfg.agents.defaults.model_presets.values().filter(|m| punibot_core::config::resolve_provider_name(&eff, &m.provider, &m.model) == provider).count()
        };

        // Named endpoints first, then the providers that are set up, then the rest.
        let mut remove = None;
        for name in self.custom_names() {
            if !matches(&name, &name) {
                continue;
            }
            let ready = self.provider_is_ready(None, &name);
            let n = count_of(&self.cfg, &name);
            let p = *crate::style::palette(ui);
            let job = provider_title(&p, &name, Some(t.custom_endpoint), ready, n, t);
            crate::style::card(ui, |ui| {
                crate::style::collapsing(job).id_salt(("custom", name.clone())).show(ui, |ui| {
                    let edit = self.providers.get_mut(&name).unwrap();
                    Self::provider_form(ui, t, &name, edit);
                    ui.label(RichText::new(t.custom_model_hint.replace("{name}", &name)).small().weak());
                    if ready {
                        let mut cat = Catalog {
                            lists: self.model_lists.clone(),
                            cfg: eff.clone(),
                            configured: configured.clone(),
                            rt,
                            state: state.clone(),
                            search: &mut self.model_search,
                        };
                        provider_models(ui, t, &name, &mut self.cfg, self.new_model.entry(name.clone()).or_default(), &mut cat, &mut actions);
                    }
                    ui.add_space(6.0);
                    if crate::style::row_action(ui, crate::icons::Icon::TRASH, t.remove, true).clicked() {
                        remove = Some(name.clone());
                    }
                });
            });
        }
        if let Some(name) = remove {
            self.providers.remove(&name);
        }

        let specs: Vec<&'static ProviderSpec> = PROVIDER_SPECS.iter().filter(|s| s.settings_alias_for.is_empty() && matches(s.name, s.label)).collect();
        let (ready_specs, other_specs): (Vec<_>, Vec<_>) = specs.into_iter().partition(|s| self.provider_is_ready(Some(s), s.name));
        for (i, group) in [ready_specs, other_specs].into_iter().enumerate() {
            if group.is_empty() {
                continue;
            }
            if i == 1 {
                crate::style::caption(ui, t.not_set_up);
            }
            for spec in group {
                let ready = i == 0;
                let n = count_of(&self.cfg, spec.name);
                let p = *crate::style::palette(ui);
                let note = spec.transcription_only.then_some(t.transcription_only);
                let job = provider_title(&p, spec.label, note, ready, n, t);
                crate::style::card(ui, |ui| {
                    crate::style::collapsing(job).id_salt(spec.name).show(ui, |ui| {
                        if spec.is_oauth {
                            self.oauth_row(ui, t, spec.name, rt, state);
                        } else if let Some(edit) = self.providers.get_mut(spec.name) {
                            Self::provider_form(ui, t, spec.name, edit);
                        }
                        // Its models, once it can be used.
                        if ready && !spec.transcription_only {
                            let mut cat = Catalog {
                                lists: self.model_lists.clone(),
                                cfg: eff.clone(),
                                configured: configured.clone(),
                                rt,
                                state: state.clone(),
                                search: &mut self.model_search,
                            };
                            provider_models(ui, t, spec.name, &mut self.cfg, self.new_model.entry(spec.name.to_string()).or_default(), &mut cat, &mut actions);
                        }
                        ui.add_space(4.0);
                    });
                });
            }
        }
        for a in actions {
            match a {
                ModelAction::Add { provider, model } => {
                    let name = punibot_core::config::add_model(&mut self.cfg, &provider, &model);
                    // The first model of all becomes the main one.
                    if punibot_core::config::main_model(&self.cfg).is_none() {
                        punibot_core::config::set_main_model(&mut self.cfg, &name);
                    }
                }
                ModelAction::Main(name) => {
                    punibot_core::config::set_main_model(&mut self.cfg, &name);
                }
                ModelAction::Remove(name) => punibot_core::config::remove_model(&mut self.cfg, &name),
            }
        }

        // A cookie file was read: keep it and save at once.
        let imported = self.providers.get_mut("gemini_web").and_then(|e| e.import.take());
        if let Some(result) = imported {
            let note = match result {
                Ok(header) => {
                    let n = header.split(';').count();
                    if let Some(e) = self.providers.get_mut("gemini_web") {
                        e.key = header;
                    }
                    match self.save(rt, state, lang) {
                        Ok(()) => {
                            self.status = Some(t.saved.to_string());
                            (t.gw_imported.replace("{n}", &n.to_string()), true)
                        }
                        Err(e) => (format!("{}: {e}", t.error), false),
                    }
                }
                Err(e) => (t.gw_import_failed.replace("{e}", &e), false),
            };
            if let Some(e) = self.providers.get_mut("gemini_web") {
                e.import_note = Some(note);
            }
        }

        ui.add_space(6.0);
        crate::style::section(ui, t.add_endpoint, None, None, |_| {}, |ui| {
            ui.horizontal(|ui| {
                ui.add(crate::style::line_edit(&mut self.new_endpoint).hint_text(t.endpoint_name).desired_width(crate::style::fit(ui, 220.0)));
                let name = punibot_core::registry::normalize_name(&self.new_endpoint).replace(' ', "_");
                let valid = !name.is_empty() && find_provider_spec(&name).is_none() && !self.providers.contains_key(&name) && name != "auto";
                if ui.add_enabled(valid, egui::Button::new(t.add)).clicked() {
                    self.providers.insert(name, ProviderEdit::default());
                    self.new_endpoint.clear();
                }
            });
        });
    }
}

/// A provider card's title: its name, a note, whether it is set up, and how
/// many models it has.
fn provider_title(p: &crate::style::Palette, label: &str, note: Option<&str>, ready: bool, models: usize, t: &Tr) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let fmt = |size: f32, color: egui::Color32| egui::TextFormat { font_id: egui::FontId::proportional(size), color, valign: egui::Align::Center, ..Default::default() };
    job.append(label, 0.0, fmt(14.0, p.fg));
    if let Some(n) = note {
        job.append(&format!("   {n}"), 0.0, fmt(12.5, p.muted_fg));
    }
    let status = if ready { t.configured } else { t.not_configured };
    job.append(&format!("   {status}"), 0.0, fmt(12.5, if ready { p.ok } else { p.muted_fg }));
    if models > 0 {
        job.append(&format!(" · {}", t.models_count.replace("{n}", &models.to_string())), 0.0, fmt(12.5, p.muted_fg));
    }
    job
}

/// The icon for an island settings section (`SettingsTab::icon`).
fn island_icon(kind: &str) -> crate::icons::Icon {
    use crate::icons::Icon;
    match kind {
        "general" => Icon::SLIDERS,
        "appearance" => Icon::APPEARANCE,
        "position" => Icon::TARGET,
        "pages" => Icon::APPS,
        "music" => Icon::PLAY,
        "focus" => Icon::TIMER,
        "tasks" => Icon::LIST,
        "notifications" => Icon::BELL,
        "mail" => Icon::MAIL,
        "calendar" => Icon::CALENDAR,
        "quota" => Icon::CHART,
        "weather" => Icon::SUN,
        "performance" => Icon::ACTIVITY,
        "wireless" => Icon::STATUS,
        "plugins" => Icon::PACKAGE,
        "about" => Icon::INFO,
        _ => Icon::PLUG,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(model: &str) -> ModelPresetConfig {
        ModelPresetConfig { model: model.into(), ..Default::default() }
    }

    /// Settings that are there when the window is opened: two models, a provider.
    fn opened() -> Config {
        let mut cfg = Config::default();
        for name in ["a", "b"] {
            cfg.agents.defaults.model_presets.insert(name.into(), preset(name));
        }
        punibot_core::config::set_main_model(&mut cfg, "a");
        cfg.providers.insert("openai".into(), ProviderConfig { api_key: Some("sk-1".into()), ..Default::default() });
        cfg
    }

    /// What is saved when `change` was made in the window while `elsewhere`
    /// happened to the settings PUNI runs with.
    fn saved(change: impl FnOnce(&mut Config, &mut BTreeMap<String, ProviderEdit>), elsewhere: impl FnOnce(&mut Config)) -> Config {
        let (mut mine, mut live) = (opened(), opened());
        let mut forms = forms_of(&mine);
        let base = unchanged(&mine, &forms);
        change(&mut mine, &mut forms);
        mine.providers = from_forms(&forms).unwrap();
        elsewhere(&mut live);
        merged(&base, &mine, &live)
    }

    /// `/model b` on the phone while the Voice page is open on the PC.
    #[test]
    fn saving_one_page_leaves_alone_what_changed_elsewhere() {
        let to_b = |live: &mut Config| {
            punibot_core::config::set_main_model(live, "b");
        };
        let next = saved(|mine, _| mine.tts.wake = !mine.tts.wake, to_b);
        assert_eq!(next.tts.wake, !Config::default().tts.wake);
        assert_eq!((next.agents.defaults.model_preset.as_deref(), next.agents.defaults.model.as_str()), (Some("b"), "b"));
        // Also when something else of the models was changed here.
        let next = saved(|mine, _| mine.agents.defaults.model_presets.get_mut("a").unwrap().max_tokens = 5_000, to_b);
        assert_eq!((next.agents.defaults.model_preset.as_deref(), next.agents.defaults.model_presets["a"].max_tokens), (Some("b"), 5_000));
        // The main model was chosen here as well: this window was saved last.
        let next = saved(
            |mine, _| {
                mine.agents.defaults.model_presets.insert("c".into(), preset("c"));
                punibot_core::config::set_main_model(mine, "c");
            },
            to_b,
        );
        assert_eq!((next.agents.defaults.model_preset.as_deref(), next.agents.defaults.model.as_str()), (Some("c"), "c"));
    }

    #[test]
    fn what_was_added_and_removed_on_both_sides_counts() {
        let next = saved(
            |mine, forms| {
                forms.get_mut("openai").unwrap().key = "sk-2".into();
                mine.agents.defaults.model_presets.remove("b");
            },
            |live| {
                live.agents.defaults.model_presets.insert("d".into(), preset("d"));
                live.agents.defaults.disabled_skills.push("x".into());
                live.providers.insert("gemini_web".into(), ProviderConfig { api_key: Some("cookie".into()), ..Default::default() });
                // For now only: the tool `my`.
                live.agents.defaults.max_tool_iterations = 99;
            },
        );
        let d = &next.agents.defaults;
        assert_eq!(d.model_presets.keys().collect::<Vec<_>>(), ["a", "d"]);
        assert_eq!((next.providers["openai"].api_key.as_deref(), next.providers["gemini_web"].api_key.as_deref()), (Some("sk-2"), Some("cookie")));
        assert_eq!((d.disabled_skills.clone(), d.max_tool_iterations), (vec!["x".to_string()], Config::default().agents.defaults.max_tool_iterations));
        // A provider that is taken out here goes, and nothing else does.
        let next = saved(|_, forms| forms.get_mut("openai").unwrap().key.clear(), |live| live.network.proxy = Some("http://127.0.0.1:1".into()));
        assert!(!next.providers.contains_key("openai") && next.network.proxy.is_some());
    }

    /// The field for the working folder of new chats is not PUNI's own folder.
    #[test]
    fn another_working_folder_leaves_punis_own_folder_alone() {
        let own = opened().agents.defaults.workspace;
        let next = saved(|mine, _| mine.agents.defaults.project_folder = "C:/dự án".into(), |_| {});
        assert_eq!((next.agents.defaults.project_folder.as_str(), next.agents.defaults.workspace), ("C:/dự án", own));
    }
}
