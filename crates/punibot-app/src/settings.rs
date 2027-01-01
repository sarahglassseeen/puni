//! Settings window: desktop preferences, providers with their models (keys,
//! addresses, and per model its limits, temperature, thinking and pictures),
//! MCP servers and Agent Plugins.

use eframe::egui::{self, RichText};
use punibot_core::config::{has_address, save_config, AgentDefaults, Config, ModelApiConfig, ModelPresetConfig, ProviderConfig, COMBO, PROVIDER_SPECS};
use punibot_core::registry::ProviderSpec;
use punibot_core::registry::find_provider_spec;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::{Lang, Tr};
use crate::platform;
use crate::prefs::{Prefs, ThemeChoice};

crate::tr_table! {
    pub struct SettingsTr ("settings") {
        endpoint_with_models: "Xoá {name} cùng {n} model của nó: {models}? Chat đang dùng các model này sẽ chuyển sang model chính.", "Remove {name} with its {n} models: {models}? Chats that use them go on with the main model.";
        endpoint_new_main: "Model chính sẽ là {model}.", "The main model will be {model}.";
        endpoint_combos: "Combo {combos} không còn model nào nên cũng bị xoá.", "No model is left in the combo {combos}, so it is removed too.";
        endpoint_no_main: "Sau đó không còn model nào: hãy thêm một model để chat tiếp.", "No model is left then: add one to go on chatting.";
        stray_models: "Model không hiện ở nhà cung cấp nào bên dưới", "Models that stand at no provider below";
        stray_gone: "{model}: {provider} không còn trong PUNI nên model này không trả lời được.", "{model}: {provider} is gone from PUNI, so this model cannot answer.";
        stray_not_set_up: "{model}: {provider} chưa được thiết lập.", "{model}: {provider} is not set up.";
        endpoint_taken: "không thêm được API {x}: thiếu link hoặc tên đã có", "the API {x} was not added: its address is missing or the name is taken";
        picture_failed: "Chưa mở được ảnh này: {path}. Nếu ảnh nằm ở ổ chưa cắm, PUNI sẽ hiện lại khi ổ có mặt; nếu không, hãy chọn ảnh khác (JPG hoặc PNG).", "This picture could not be opened: {path}. If it lies on a drive that is not plugged in, PUNI shows it once the drive is back; if not, choose another one (JPG or PNG).";
        import_replaces: "Sẽ thay những gì bạn đã thiết lập ở đây: {x}.", "This will replace what you have set up here: {x}.";
        import_replaces_none: "Không thay gì bạn đã thiết lập ở đây. Mục trống hoặc đang tắt trong nanobot không được nhập đè.", "Nothing you have set up here is replaced. What is empty or switched off in nanobot is not laid over it.";
        unsaved: "Chưa lưu: {x}", "Not saved: {x}";
        unsaved_left: "Những gì bạn nhập lần trước vẫn còn đây, chưa lưu: {x}", "What you typed last time is still here, not saved: {x}";
        discard: "Bỏ thay đổi", "Discard changes";
        saved_but: "Đã lưu, trừ: {x}", "Saved, except: {x}";
        server_new: "máy chủ mới", "new server";
        server_not_whole: "còn thiếu tên, lệnh hoặc URL", "its name, command or URL is missing";
        taken_out: "xoá {x}", "{x} removed";
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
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
    /// When the key or the address was changed last, and whether the address is
    /// one that is being written letter by letter ([`ProviderEdit::settled`]).
    changed: Option<Instant>,
    half_typed: bool,
}

/// A map as it stands in its field. (Through a `Value`, which sorts the keys: a
/// `HashMap` gives them in another order each time, and what nobody has touched
/// would read as changed.)
fn map_text<T: serde::Serialize>(v: &Option<T>) -> String {
    v.as_ref().and_then(|m| serde_json::to_value(m).ok()).map(|m| format!("{m:#}")).unwrap_or_default()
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
            changed: None,
            half_typed: false,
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

    /// What is typed into its fields.
    fn texts(&mut self) -> [&mut String; 7] {
        [&mut self.key, &mut self.base, &mut self.headers, &mut self.query, &mut self.body, &mut self.region, &mut self.profile]
    }

    fn is_set(&self) -> bool {
        !self.key.trim().is_empty() || !self.base.trim().is_empty()
    }

    /// It can be asked: not with a key alone where the address is the owner's to
    /// give, for the key would have nowhere to go.
    fn is_ready(&self, name: &str) -> bool {
        self.is_set() && has_address(find_provider_spec(name), Some(&self.base))
    }

    /// The owner is done with the key and the address, so they may be used. An
    /// address written by hand is another one at every pause ("https://gate.co"
    /// on the way to ".com"), and the key would go there: it counts when the
    /// field is left. A pasted one is whole.
    fn settled(&self) -> bool {
        !self.half_typed && self.changed.is_none_or(|at| at.elapsed() >= TYPING)
    }
}

/// An API that is being added: where it is, its key, and a name if one is wanted.
#[derive(Default)]
struct NewApi {
    base: String,
    key: String,
    name: String,
}

impl NewApi {
    fn is_empty(&self) -> bool {
        [&self.base, &self.key, &self.name].iter().all(|t| t.trim().is_empty())
    }

    /// What it is called while it is not added (never its key).
    fn label(&self) -> String {
        let typed = [&self.name, &self.base].into_iter().map(|t| t.trim()).find(|t| !t.is_empty());
        typed.unwrap_or(if self.is_empty() { "" } else { "API" }).to_string()
    }
}

/// How long after the last letter somebody counts as done typing.
const TYPING: Duration = Duration::from_millis(1_000);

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
pub(crate) fn both_changes(base: Option<&Value>, mine: Option<&Value>, live: Option<&Value>) -> Option<Value> {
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
/// switched off, cookies that were renewed. Where both changed the same, `mine`
/// counts, or with `mine_first` off what was chosen elsewhere.
fn merged(base: &Config, mine: &Config, live: &Config, mine_first: bool) -> Config {
    let (first, then) = if mine_first { (mine, live) } else { (live, mine) };
    let mut next = live.clone();
    next.providers = joined(&base.providers, &first.providers, &then.providers);
    next.network = joined(&base.network, &first.network, &then.network);
    next.tools.restrict_to_workspace = joined(&base.tools.restrict_to_workspace, &first.tools.restrict_to_workspace, &then.tools.restrict_to_workspace);
    next.tools.exec.enable = joined(&base.tools.exec.enable, &first.tools.exec.enable, &then.tools.exec.enable);
    next.tools.coding = joined(&base.tools.coding, &first.tools.coding, &then.tools.coding);
    next.tts = joined(&base.tts, &first.tts, &then.tts);
    let (b, f, t) = (&base.agents.defaults, &first.agents.defaults, &then.agents.defaults);
    let d = &mut next.agents.defaults;
    *d = joined(b, f, t);
    // The main model and its copy in the defaults (`config::set_main_model`)
    // belong together: both come from whoever chose it.
    let chosen_first = f.model_preset != b.model_preset;
    if chosen_first || t.model_preset != b.model_preset {
        let from = if chosen_first { f } else { t };
        (d.model_preset, d.model, d.provider) = (from.model_preset.clone(), from.model.clone(), from.provider.clone());
        (d.max_tokens, d.context_window_tokens, d.temperature, d.reasoning_effort) = (from.max_tokens, from.context_window_tokens, from.temperature, from.reasoning_effort.clone());
    }
    // The agent may have set this one for the time being (the tool `my`):
    // that is not written down.
    d.max_tool_iterations = mine.agents.defaults.max_tool_iterations;
    next
}

/// The settings of a window (`mine`, its forms and the proxy) laid over those
/// there are now: only what was typed in it since `base` counts (`mine_first`:
/// as in [`merged`]).
fn typed_over(base: &Config, mine: &Config, forms: &BTreeMap<String, ProviderEdit>, proxy: &str, live: &Config, mine_first: bool) -> (Config, BTreeMap<String, ProviderEdit>, String) {
    // A form that cannot be read yet (half an `extraBody`) stays as it was typed.
    let (good, odd): (BTreeMap<_, _>, BTreeMap<_, _>) = forms.clone().into_iter().partition(|(name, f)| f.to_config(name).is_ok());
    let mut mine = mine.clone();
    mine.providers = from_forms(&good).unwrap_or_default();
    mine.providers.extend(odd.keys().filter_map(|name| Some((name.clone(), base.providers.get(name)?.clone()))));
    mine.network.proxy = proxy_of(proxy);
    let mut next = merged(base, &mine, live, mine_first);
    // (`merged` leaves out what the agent has set for now; here it is no change.)
    next.agents.defaults.max_tool_iterations = live.agents.defaults.max_tool_iterations;
    let mut forms = forms_of(&next);
    forms.extend(odd);
    let proxy = next.network.proxy.clone().unwrap_or_default();
    (next, forms, proxy)
}

fn differ<T: serde::Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_value(a).ok() != serde_json::to_value(b).ok()
}

/// `d` with the models of `of`: which there are, which is the main one, and the
/// others that name one.
fn with_models_of(d: AgentDefaults, of: &AgentDefaults) -> AgentDefaults {
    let of = of.clone();
    AgentDefaults {
        model_presets: of.model_presets,
        model_preset: of.model_preset,
        model_call_order: of.model_call_order,
        fallback_models: of.fallback_models,
        utility_model: of.utility_model,
        model: of.model,
        provider: of.provider,
        max_tokens: of.max_tokens,
        context_window_tokens: of.context_window_tokens,
        temperature: of.temperature,
        reasoning_effort: of.reasoning_effort,
        ..d
    }
}

/// A setting that was left unsaved is there again, unless it is another by now
/// than it was `before`: that was chosen later.
fn back<T: PartialEq>(before: T, left: T, now: &mut T) {
    if *now == before {
        *now = left;
    }
}

/// [`back`] for a text, not for one that was emptied.
fn text_back(before: &str, left: String, now: &mut String) {
    if !left.trim().is_empty() {
        back(before.to_string(), left, now);
    }
}

/// What was typed and not saved when the window was left: a click on any chat
/// closes it. It stands there again when it opens (as the channels, the MCP
/// servers and the rules do on their pages).
struct Left {
    base: Config,
    cfg: Config,
    providers: BTreeMap<String, ProviderEdit>,
    proxy: String,
    new_api: NewApi,
    new_model: HashMap<String, String>,
    api: Option<(punibot_core::gemini_api::Settings, String)>,
    rules: Option<punibot_core::rules::Settings>,
    remote: Option<(punibot_core::remote::Settings, String)>,
}

thread_local! {
    static LEFT: RefCell<Option<Left>> = const { RefCell::new(None) };
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        let unsaved = self.unsaved();
        // (Also when there is nothing: what an older window left would come back
        // over what was saved in this one.)
        let left = (!unsaved.is_empty()).then(|| Left {
            base: self.base.clone(),
            cfg: self.cfg.clone(),
            providers: std::mem::take(&mut self.providers),
            proxy: std::mem::take(&mut self.proxy),
            new_api: std::mem::take(&mut self.new_api),
            new_model: std::mem::take(&mut self.new_model),
            api: unsaved.contains(&Tab::Api).then(|| (self.api.clone(), self.api_port.clone())),
            rules: unsaved.contains(&Tab::Rules).then(|| self.rules.clone()),
            remote: unsaved.contains(&Tab::Remote).then(|| (self.remote.clone(), self.remote_page.port_text.clone())),
        });
        let _ = LEFT.try_with(|l| *l.borrow_mut() = left);
    }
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
    new_api: NewApi,
    new_combo: String,
    /// APIs and combos added since the window was opened: their cards stand open.
    added: HashSet<String>,
    /// provider name -> the model id typed (or picked) to add to it.
    new_model: HashMap<String, String>,
    /// Model ids per provider, read from its `/models` endpoint.
    model_lists: Arc<Mutex<HashMap<String, Asked>>>,
    model_search: String,
    /// The endpoint whose card asks whether to remove it with its models.
    removing: Option<String>,
    status: Option<String>,
    /// What was unsaved when `status` was said: it goes once that is another.
    status_for: Option<Vec<String>>,
    /// Something was typed before the window was left, and stands here again.
    came_back: bool,
    /// provider name -> sign-in status line, written by background tasks.
    login: Arc<Mutex<HashMap<String, String>>>,
    mcp: crate::mcp_page::McpPage,
    coding: crate::coding_page::CodingPage,
    voice: crate::voice_page::VoicePage,
    /// "Import from nanobot": preview of `~/.nanobot/config.json`, the parts
    /// chosen, and the result line.
    import_preview: Option<Result<punibot_core::config::ImportPreview, String>>,
    import_choice: punibot_core::config::ImportChoice,
    /// What an import would replace here, for which choice, and when that was found.
    import_replaces: Option<(punibot_core::config::ImportChoice, Instant, Vec<String>)>,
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

/// The address and the key of a provider.
type Access = (Option<String>, Option<String>);

/// A provider's model list with what it was asked with: another address or key
/// is asked again, and what the old one says does not count any more.
struct Asked {
    with: Access,
    list: ModelList,
}

/// What the model fields need to offer model names: the lists, the config
/// with unsaved provider edits, and which providers can be asked.
struct Catalog<'a> {
    lists: Arc<Mutex<HashMap<String, Asked>>>,
    cfg: Arc<Config>,
    configured: HashSet<String>,
    /// Nobody is typing in the form above ([`ProviderEdit::settled`]).
    settled: bool,
    rt: &'a Runtime,
    state: Arc<AppState>,
    search: &'a mut String,
}

impl Catalog<'_> {
    /// Configured providers, and local servers (Ollama, LM Studio, …) that
    /// need no key, can be asked for their models.
    fn listable(&self, provider: &str) -> bool {
        let local = find_provider_spec(provider).is_some_and(|s| s.is_local && has_address(Some(s), None));
        (local || self.configured.contains(provider)) && punibot_core::model_list::can_list(provider)
    }

    /// The address and key `provider` is asked with now.
    fn access(&self, provider: &str) -> Access {
        self.cfg.providers.get(provider).map(|p| (p.api_base.clone(), p.api_key.clone())).unwrap_or_default()
    }

    fn get(&self, provider: &str) -> Option<ModelList> {
        let with = self.access(provider);
        self.lists.lock().unwrap().get(provider).filter(|a| a.with == with).map(|a| a.list.clone())
    }

    /// Start fetching `provider`'s models unless already done (or `force`).
    fn fetch(&self, ctx: &egui::Context, provider: &str, force: bool) {
        let with = self.access(provider);
        {
            let mut lists = self.lists.lock().unwrap();
            if !force && lists.get(provider).is_some_and(|a| a.with == with) {
                return;
            }
            lists.insert(provider.to_string(), Asked { with: with.clone(), list: ModelList::Loading });
        }
        let (lists, cfg, http, ctx, name) = (self.lists.clone(), self.cfg.clone(), self.state.http.clone(), ctx.clone(), provider.to_string());
        self.rt.spawn(async move {
            let result = match punibot_core::model_list::list_models(&http, &cfg, &name).await {
                Ok(ids) => ModelList::Ready(ids),
                Err(e) => ModelList::Failed(e),
            };
            let mut lists = lists.lock().unwrap();
            // (Another address may have been asked meanwhile.)
            if lists.get(&name).is_some_and(|a| a.with == with) {
                lists.insert(name, Asked { with, list: result });
            }
            drop(lists);
            ctx.request_repaint();
        });
    }
}

/// A model id to add to `provider`: typed, or picked from the provider's
/// own list (fetched once the provider is set up). Returned are those to be
/// added now (the button, Enter in the field, each one picked).
fn model_add_field(ui: &mut egui::Ui, id: &str, t: &Tr, provider: &str, mine: &[String], model: &mut String, cat: &mut Catalog) -> Vec<String> {
    let p = *crate::style::palette(ui);
    let listable = cat.listable(provider);
    if listable && cat.settled {
        cat.fetch(ui.ctx(), provider, false);
    } else if listable {
        ui.ctx().request_repaint_after(TYPING);
    }
    let list = if listable { cat.get(provider) } else { None };
    let mut add = false;
    // (Several can be picked one after the other: the list stays open.)
    let mut picked: Vec<String> = Vec::new();
    ui.horizontal_wrapped(|ui| {
        let field = ui.add(crate::style::line_edit(model).hint_text(t.model_id_hint).desired_width(crate::style::fit(ui, 260.0)));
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
                if resp.clicked() {
                    cat.search.clear();
                }
                egui::Popup::menu(&resp).id(egui::Id::unique(("model-list-popup", id))).align(egui::RectAlign::BOTTOM_START).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                    ui.set_min_width(300.0);
                    ui.add(crate::style::line_edit(cat.search).hint_text(t.model_list_search).desired_width(f32::INFINITY));
                    ui.add_space(4.0);
                    let needle = cat.search.trim().to_lowercase();
                    egui::ScrollArea::vertical().id_salt(("model-list", id)).max_height(340.0).show(ui, |ui| {
                        for m in ids.iter().filter(|m| needle.is_empty() || m.to_lowercase().contains(&needle)) {
                            let there = mine.iter().any(|id| id == punibot_core::config::own_id(provider, m) || id == m);
                            if crate::style::menu_item(ui, there, m.as_str()).clicked() && !there {
                                picked.push(m.clone());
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
    if add {
        picked.push(std::mem::take(model).trim().to_string());
    }
    picked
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
    // (Above the models: with every one that is picked the list below grows, and the
    // menu that is open stays where it is.)
    let there: Vec<String> = mine.iter().filter_map(|n| cfg.agents.defaults.model_presets.get(n)).map(|m| punibot_core::config::own_id(provider, &m.model).to_string()).collect();
    for model in model_add_field(ui, &format!("add-model-{provider}"), t, provider, &there, new_model, cat) {
        actions.push(ModelAction::Add { provider: provider.to_string(), model });
    }
    ui.add_space(4.0);
    for name in &mine {
        let Some(preset) = cfg.agents.defaults.model_presets.get_mut(name) else { continue };
        let short = punibot_core::config::own_id(provider, &preset.model).to_string();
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
}

impl SettingsWindow {
    pub fn new(cfg: Config) -> Self {
        let providers = forms_of(&cfg);
        let api = punibot_core::gemini_api::Settings::from_config(&cfg);
        let rules = punibot_core::rules::Settings::from_config(&cfg);
        let remote = punibot_core::remote::Settings::from_config(&cfg);
        let remote_page = crate::remote_page::RemotePage::new(&remote);
        let channels = crate::channels_page::ChannelsPage::open(&cfg);
        let mcp = crate::mcp_page::McpPage::open(&cfg.tools.mcp_servers);
        let mut win = Self {
            open: true,
            tab: Tab::General,
            island_tab: String::new(),
            proxy: cfg.network.proxy.clone().unwrap_or_default(),
            base: unchanged(&cfg, &providers),
            cfg,
            providers,
            filter: String::new(),
            new_api: NewApi::default(),
            new_combo: String::new(),
            added: HashSet::new(),
            new_model: HashMap::new(),
            model_lists: Arc::new(Mutex::new(HashMap::new())),
            model_search: String::new(),
            removing: None,
            status: None,
            status_for: None,
            came_back: false,
            login: Arc::new(Mutex::new(HashMap::new())),
            mcp,
            coding: crate::coding_page::CodingPage::default(),
            voice: crate::voice_page::VoicePage::default(),
            import_preview: None,
            import_choice: punibot_core::config::ImportChoice { models: true, channels: true, mcp: true, tools: false, workspace: false },
            import_replaces: None,
            import_msg: None,
            channels,
            api_port: api.port.to_string(),
            api,
            rules,
            rules_page: Default::default(),
            remote,
            remote_page,
        };
        if let Some(left) = LEFT.try_with(|l| l.borrow_mut().take()).ok().flatten() {
            win.take_back(left);
        }
        win.came_back = !win.unsaved().is_empty() || !win.channels.unsaved().is_empty() || !win.mcp.unsaved("").is_empty();
        win
    }

    /// Puts what was typed in the window before this one back into its forms, but
    /// only where nobody has chosen anything since (the main model under the
    /// composer), and nothing that was removed or emptied: "Close" gives that up,
    /// and the next Save of something else would carry it out.
    fn take_back(&mut self, mut left: Left) {
        let now = self.base.clone();
        // (Custom has a form also when it was removed: like the others it is there again.)
        if let Some(form) = left.providers.get_mut("custom").filter(|f| !f.is_set()) {
            *form = ProviderEdit::from(left.base.providers.get("custom"));
        }
        for (name, form) in &mut left.providers {
            let of = |cfg: &Config| ProviderEdit::from(cfg.providers.get(name));
            let (mut before, mut here) = (of(&left.base), of(&now));
            for ((text, before), here) in form.texts().into_iter().zip(before.texts()).zip(here.texts()) {
                if before != here || text.trim().is_empty() {
                    text.clone_from(here);
                }
            }
        }
        for (name, p) in &left.base.providers {
            left.providers.entry(name.clone()).or_insert_with(|| ProviderEdit::from(Some(p)));
        }
        let (was, d) = (&left.base.agents.defaults, &mut left.cfg.agents.defaults);
        if was.model_presets.keys().any(|name| !d.model_presets.contains_key(name)) {
            let presets_left: HashSet<String> = d.model_presets.keys().cloned().collect();
            // A model that was removed is there again: so is what its removal had
            // changed with it (the main model, the one for small jobs).
            let mut presets = was.model_presets.clone();
            for (name, p) in &mut d.model_presets {
                // (Its place in a combo as well.)
                let Some(before) = was.model_presets.get(name).map(|w| &w.combo).filter(|c| !c.is_empty()) else { continue };
                if before.iter().filter(|m| presets_left.contains(*m)).eq(&p.combo) {
                    p.combo.clone_from(before);
                }
            }
            presets.extend(std::mem::take(&mut d.model_presets));
            *d = AgentDefaults { model_presets: presets, ..with_models_of(d.clone(), was) };
        }
        if left.proxy.trim().is_empty() {
            left.proxy = left.base.network.proxy.clone().unwrap_or_default();
        }
        if left.cfg.tts.api_key.is_none() {
            left.cfg.tts.api_key = left.base.tts.api_key.clone();
        }
        (self.cfg, self.providers, self.proxy) = typed_over(&left.base, &left.cfg, &left.providers, &left.proxy, &now, false);
        (self.new_api, self.new_model) = (left.new_api, left.new_model);
        if let Some((api, port)) = left.api {
            let was = punibot_core::gemini_api::Settings::from_config(&left.base);
            back(was.enabled, api.enabled, &mut self.api.enabled);
            back(was.rate_limit, api.rate_limit, &mut self.api.rate_limit);
            back(was.video_timeout_minutes, api.video_timeout_minutes, &mut self.api.video_timeout_minutes);
            text_back(&was.host, api.host, &mut self.api.host);
            text_back(&was.api_key, api.api_key, &mut self.api.api_key);
            text_back(&was.admin_key, api.admin_key, &mut self.api.admin_key);
            text_back(&was.port.to_string(), port, &mut self.api_port);
        }
        if let Some(rules) = left.rules {
            let was = punibot_core::rules::Settings::from_config(&left.base);
            back(was.enabled, rules.enabled, &mut self.rules.enabled);
            back(was.max_rewrites, rules.max_rewrites, &mut self.rules.max_rewrites);
            text_back(&was.fallback, rules.fallback, &mut self.rules.fallback);
        }
        // (Its switch works at once, and may stand otherwise by now.)
        if let Some((remote, port)) = left.remote {
            let was = punibot_core::remote::Settings::from_config(&left.base);
            back(was.discoverable, remote.discoverable, &mut self.remote.discoverable);
            text_back(&was.device_name, remote.device_name, &mut self.remote.device_name);
            text_back(&was.port.to_string(), port, &mut self.remote_page.port_text);
        }
    }

    /// Goes on with `live`, the settings there are now; what was typed here and
    /// is not saved stays.
    fn follow(&mut self, live: Config) {
        (self.cfg, self.providers, self.proxy) = typed_over(&self.base, &self.cfg, &self.providers, &self.proxy, &live, true);
        self.base = unchanged(&live, &forms_of(&live));
        self.channels.follow(&live);
        self.mcp.follow(&live.tools.mcp_servers);
        self.import_replaces = None;
    }

    /// Forgets what was typed and not saved.
    fn discard(&mut self, live: Config) {
        (self.cfg, self.providers) = (self.base.clone(), forms_of(&self.base));
        self.proxy = self.base.network.proxy.clone().unwrap_or_default();
        self.new_api = NewApi::default();
        self.new_model.clear();
        self.removing = None;
        self.api = punibot_core::gemini_api::Settings::from_config(&live);
        self.api_port = self.api.port.to_string();
        self.rules = punibot_core::rules::Settings::from_config(&live);
        self.remote = punibot_core::remote::Settings::from_config(&live);
        self.remote_page.port_text = self.remote.port.to_string();
        // These two keep a copy of what was typed.
        self.coding = Default::default();
        self.voice = Default::default();
        self.channels.discard();
        self.mcp.discard();
        self.came_back = false;
        self.follow(live);
    }

    /// The sections with something that is typed or switched and not saved.
    /// (Channels, MCP servers and the text of the rules know that themselves.)
    fn unsaved(&self) -> Vec<Tab> {
        let (m, b) = (&self.cfg, &self.base);
        // The models are on another page than the rest of the defaults.
        let rest = with_models_of(m.agents.defaults.clone(), &b.agents.defaults);
        let general = differ(&rest, &b.agents.defaults)
            || proxy_of(&self.proxy) != b.network.proxy
            || (m.tools.restrict_to_workspace, m.tools.exec.enable) != (b.tools.restrict_to_workspace, b.tools.exec.enable);
        let named = !self.new_api.is_empty() || self.new_model.values().any(|v| !v.trim().is_empty());
        let providers = named || differ(&m.agents.defaults, &rest) || from_forms(&self.providers).map_or(true, |p| differ(&p, &b.providers));
        let (r, rules) = (&self.rules, punibot_core::rules::Settings::from_config(b));
        let (n, remote) = (&self.remote, punibot_core::remote::Settings::from_config(b));
        let api = punibot_core::gemini_api::Settings::from_config(b);
        let all = [
            (Tab::General, general),
            (Tab::Providers, providers),
            (Tab::Rules, (r.enabled, r.max_rewrites, r.fallback.trim()) != (rules.enabled, rules.max_rewrites, rules.fallback.as_str())),
            (Tab::Remote, (n.discoverable, n.device_name.trim(), self.remote_page.port_text.trim()) != (remote.discoverable, remote.device_name.as_str(), remote.port.to_string().as_str())),
            (Tab::Coding, differ(&m.tools.coding, &b.tools.coding)),
            (Tab::Voice, differ(&m.tts, &b.tts)),
            (Tab::Api, self.api_port.trim() != api.port.to_string() || punibot_core::gemini_api::Settings { port: api.port, ..self.api.clone() } != api),
        ];
        all.into_iter().filter(|(_, changed)| *changed).map(|(tab, _)| tab).collect()
    }

    /// The owner's own APIs: config entries that are not registry providers, and the
    /// one called Custom once something stands in it.
    fn custom_names(&self) -> Vec<String> {
        let own = |(name, edit): &(&String, &ProviderEdit)| match find_provider_spec(name) {
            Some(s) => s.name == "custom" && (edit.is_set() || !punibot_core::config::models_of(&self.cfg, name).is_empty()),
            None => true,
        };
        self.providers.iter().filter(own).map(|(name, _)| name.clone()).collect()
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
        let (saved, another_proxy) = rt.block_on(async {
            let mut live = state.config.write().await;
            let mut next = merged(&self.base, &self.cfg, &live, true);
            api.write(&mut next);
            rules.write(&mut next);
            remote.write(&mut next);
            save_config(&next).map_err(|e| e.to_string())?;
            let proxy = punibot_core::config::network_proxy;
            let another_proxy = proxy(&live) != proxy(&next);
            *live = next.clone();
            Ok::<_, String>((next, another_proxy))
        })?;
        self.providers = forms_of(&saved);
        self.proxy = saved.network.proxy.clone().unwrap_or_default();
        self.base = unchanged(&saved, &self.providers);
        // As they are read again: without a blank typed at the end.
        self.api = punibot_core::gemini_api::Settings::from_config(&saved);
        self.api_port = self.api.port.to_string();
        self.rules.fallback = self.rules.fallback.trim().to_string();
        self.remote = punibot_core::remote::Settings::from_config(&saved);
        self.remote_page.port_text = self.remote.port.to_string();
        self.channels.follow(&saved);
        self.mcp.follow(&saved.tools.mcp_servers);
        self.cfg = saved;
        // A new key or a top-up: every model gets a new chance.
        state.model_health.clear();
        let st = state.clone();
        rt.spawn(async move { punibot_core::gemini_api::sync(&st).await });
        let st = state.clone();
        rt.spawn(async move { punibot_core::remote::sync(&st).await });
        if another_proxy {
            // Those that use it go on with the old one until they hear of it. (Not
            // with every Save: servers that have failed would be started again.)
            let st = state.clone();
            rt.spawn(async move {
                let cfg = st.config.read().await.clone();
                st.mcp.sync_from_config(&st.http, &cfg).await;
            });
            // The chat channels do not wait for that, which can take a minute. Each
            // goes by the settings of its moment: the forms are saved right behind
            // this, and an older copy would bring the old token back.
            let st = state.clone();
            rt.spawn(async move {
                let cfg = st.config.read().await.clone();
                let through_it: Vec<&String> = cfg.channels.iter().filter(|(_, c)| c["useProxy"] == true).map(|(name, _)| name).collect();
                for name in through_it {
                    let now = st.config.read().await.clone();
                    st.channels.sync_channel(&st, &now, name).await;
                }
            });
        }
        Ok(())
    }

    /// The Save button of the window: saves what stands in the forms of all
    /// sections, those of the channels and MCP servers as their own buttons do,
    /// and says what could not be saved. `true`: the settings were.
    fn save_all(&mut self, rt: &Runtime, state: &Arc<AppState>, t: &Tr, lang: &Lang) -> bool {
        let st = SettingsTr::get(lang);
        let mut left = Vec::new();
        // A name that stands in a field whose "Add" was not pressed is meant, too.
        for (provider, model) in std::mem::take(&mut self.new_model) {
            if !model.trim().is_empty() {
                self.add_model(&provider, model.trim());
            }
        }
        if !self.new_combo.trim().is_empty() {
            self.add_combo();
        }
        if !self.new_api.is_empty() && !self.add_api() {
            left.push(st.endpoint_taken.replace("{x}", &self.new_api.label()));
        }
        let saved = self.save(rt, state, lang);
        left.extend(self.channels.save_all(t, rt, state, &mut self.cfg));
        left.extend(self.mcp.save_all(t, st, rt, state, &mut self.cfg));
        let left = left.join("; ");
        self.status = Some(match &saved {
            Ok(()) if left.is_empty() => t.saved.to_string(),
            Ok(()) => st.saved_but.replace("{x}", &left),
            Err(e) if left.is_empty() => format!("{}: {e}", t.error),
            Err(e) => format!("{}: {e}; {left}", t.error),
        });
        (self.status_for, self.came_back) = (None, false);
        saved.is_ok()
    }

    /// Adds a model of `provider`; the first of all becomes the main one.
    fn add_model(&mut self, provider: &str, model: &str) {
        let name = punibot_core::config::add_model(&mut self.cfg, provider, model);
        if punibot_core::config::main_model(&self.cfg).is_none() {
            punibot_core::config::set_main_model(&mut self.cfg, &name);
        }
    }

    /// Takes an endpoint out of the forms, with its models.
    fn remove_endpoint(&mut self, name: &str) {
        let mut next = self.effective_cfg();
        punibot_core::config::remove_endpoint(&mut next, name);
        self.cfg.agents.defaults = next.agents.defaults;
        self.cfg.providers.remove(name);
        self.providers.remove(name);
        if find_provider_spec(name).is_some() {
            self.providers.insert(name.to_string(), ProviderEdit::default());
        }
        self.new_model.remove(name);
        self.removing = None;
    }

    /// Models that no card below shows: their endpoint is gone (up to 0.7.2 they
    /// were left behind), or their provider is not set up any more.
    fn stray_models(&self, eff: &Config) -> Vec<punibot_core::config::ModelChoice> {
        let shown = |c: &punibot_core::config::ModelChoice| {
            let spec = find_provider_spec(&c.provider);
            c.provider == COMBO || spec.is_none_or(|s| s.settings_alias_for.is_empty()) && self.provider_is_ready(spec, &c.provider)
        };
        punibot_core::config::model_choices(eff).into_iter().filter(|c| !shown(c)).collect()
    }

    /// The name and the address of the API typed under "Add an API", when they can
    /// be used: the name typed, else one made from the address.
    fn new_api_as(&self) -> Option<(String, String)> {
        let address = punibot_core::config::api_address(&self.new_api.base)?;
        let taken = |n: &str| n == COMBO || self.providers.keys().any(|k| punibot_core::registry::normalize_name(k) == n);
        let typed = punibot_core::registry::normalize_name(&self.new_api.name).replace([' ', '/'], "_");
        if typed.is_empty() {
            return Some((punibot_core::config::name_for_api(&address, taken), address));
        }
        (find_provider_spec(&typed).is_none() && !taken(&typed) && typed != "auto").then_some((typed, address))
    }

    /// Makes a combo with the name that was typed. It begins with the main model.
    fn add_combo(&mut self) {
        let choices = punibot_core::config::model_choices(&self.cfg);
        let main = punibot_core::config::main_model(&self.cfg);
        let mut single = choices.iter().filter(|c| c.provider != COMBO).map(|c| c.name.clone());
        let Some(first) = main.filter(|m| single.clone().any(|n| n == *m)).or_else(|| single.next()) else { return };
        if let Some(name) = punibot_core::config::add_combo(&mut self.cfg, &std::mem::take(&mut self.new_combo), &[first]) {
            self.added.insert(name);
        }
    }

    /// The combos: each with its models in the order they are tried, and the field for
    /// one more.
    fn combos_section(&mut self, ui: &mut egui::Ui, t: &Tr, eff: &Config) {
        use crate::icons::Icon;
        enum Act {
            Order(String, Vec<String>),
            Main(String),
            Remove(String),
        }
        let p = *crate::style::palette(ui);
        let (combos, single): (Vec<_>, Vec<_>) = punibot_core::config::model_choices(eff).into_iter().partition(|c| c.provider == COMBO);
        let label_of = |name: &str| single.iter().find(|c| c.name == name).map_or_else(|| name.to_string(), |c| format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)));
        let main = punibot_core::config::main_model(&self.cfg);
        let mut act = None;
        crate::style::section(ui, t.combos, Some(combos.len()), Some(t.combos_help), |_| {}, |ui| {
            for c in &combos {
                let models = punibot_core::config::combo_models(&self.cfg, &c.name);
                let is_main = main.as_deref() == Some(c.name.as_str());
                let mut job = egui::text::LayoutJob::default();
                let mut add = |text: String, size: f32, color: egui::Color32| job.append(&text, 0.0, egui::TextFormat { font_id: egui::FontId::proportional(size), color, valign: egui::Align::Center, ..Default::default() });
                add(c.name.clone(), 14.0, p.fg);
                add(format!("   {}", t.models_count.replace("{n}", &models.len().to_string())), 12.5, p.muted_fg);
                if is_main {
                    add(format!("   {}", t.main_badge), 12.5, p.accent);
                }
                crate::style::card(ui, |ui| {
                    crate::style::collapsing(job).id_salt(("combo", c.name.as_str())).default_open(self.added.contains(&c.name)).show(ui, |ui| {
                        // (Above the models, as in the list of an API: the menu stays open and in its place.)
                        let pill = crate::style::pill_with(ui, Some(Icon::PLUS), t.combo_add_model, true, true);
                        egui::Popup::menu(&pill).id(egui::Id::unique(("combo-models", c.name.as_str()))).align(egui::RectAlign::BOTTOM_START).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                            ui.set_min_width(300.0);
                            egui::ScrollArea::vertical().id_salt(("combo-list", c.name.as_str())).max_height(340.0).show(ui, |ui| {
                                for m in &single {
                                    let there = models.contains(&m.name);
                                    if crate::style::menu_item(ui, there, label_of(&m.name)).clicked() && !(there && models.len() == 1) {
                                        let mut next = models.clone();
                                        if there { next.retain(|n| *n != m.name) } else { next.push(m.name.clone()) }
                                        act = Some(Act::Order(c.name.clone(), next));
                                    }
                                }
                            });
                        });
                        ui.add_space(6.0);
                        for (i, m) in models.iter().enumerate() {
                            ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 32.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let mut moved = None;
                                if ui.add_enabled_ui(models.len() > 1, |ui| crate::style::icon_button(ui, Icon::X, t.combo_drop)).inner.clicked() {
                                    moved = Some(None);
                                }
                                if ui.add_enabled_ui(i + 1 < models.len(), |ui| crate::style::icon_button(ui, Icon::ARROW_DOWN, t.combo_down)).inner.clicked() {
                                    moved = Some(Some(i + 1));
                                }
                                if ui.add_enabled_ui(i > 0, |ui| crate::style::icon_button(ui, Icon::ARROW_UP, t.combo_up)).inner.clicked() {
                                    moved = Some(Some(i - 1));
                                }
                                if let Some(to) = moved {
                                    let mut next = models.clone();
                                    let it = next.remove(i);
                                    if let Some(to) = to {
                                        next.insert(to, it);
                                    }
                                    act = Some(Act::Order(c.name.clone(), next));
                                }
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    ui.label(RichText::new(format!("{}.", i + 1)).size(13.0).color(p.muted_fg));
                                    ui.add(egui::Label::new(RichText::new(label_of(m)).size(13.5).color(p.body)).truncate());
                                });
                            });
                        }
                        if models.len() == 1 {
                            ui.add(egui::Label::new(RichText::new(t.combo_only_one).size(12.5).color(p.warn)).wrap());
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if !is_main && crate::style::secondary_button(ui, Some(Icon::CHECK), t.set_main).clicked() {
                                act = Some(Act::Main(c.name.clone()));
                            }
                            if crate::style::row_action(ui, Icon::TRASH, t.remove_combo, true).clicked() {
                                act = Some(Act::Remove(c.name.clone()));
                            }
                        });
                    });
                });
            }
            ui.add_space(6.0);
            if single.is_empty() {
                ui.add(egui::Label::new(RichText::new(t.combo_needs_model).size(12.5).color(p.muted_fg)).wrap());
                return;
            }
            ui.horizontal_wrapped(|ui| {
                let field = ui.add(crate::style::line_edit(&mut self.new_combo).id_salt("new-combo").hint_text(t.combo_name).desired_width(crate::style::fit(ui, 260.0)));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if crate::style::secondary_button(ui, Some(Icon::PLUS), t.add_combo).clicked() || enter {
                    self.add_combo();
                }
            });
        });
        match act {
            Some(Act::Order(name, models)) => {
                if let Some(preset) = self.cfg.agents.defaults.model_presets.get_mut(&name) {
                    preset.combo = models;
                }
                // (What is copied from the main one is its first model.)
                if main.as_deref() == Some(name.as_str()) {
                    punibot_core::config::set_main_model(&mut self.cfg, &name);
                }
            }
            Some(Act::Main(name)) => _ = punibot_core::config::set_main_model(&mut self.cfg, &name),
            Some(Act::Remove(name)) => punibot_core::config::remove_model(&mut self.cfg, &name),
            None => {}
        }
    }

    /// Adds that API beside those there are. `false`: it cannot be used.
    fn add_api(&mut self) -> bool {
        let Some((name, base)) = self.new_api_as() else { return false };
        let key = std::mem::take(&mut self.new_api).key.trim().to_string();
        self.providers.insert(name.clone(), ProviderEdit { base, key, ..Default::default() });
        self.added.insert(name);
        true
    }

    /// What is another on the General page, in words.
    fn changed_general(&self, t: &Tr) -> Vec<String> {
        let (m, b) = (&self.cfg, &self.base);
        let (d, was) = (&m.agents.defaults, &b.agents.defaults);
        let all = [
            (t.memory_section, d.memory_review != was.memory_review || differ(&d.dream, &was.dream)),
            (t.default_workspace, d.project_folder != was.project_folder),
            (t.restrict_default, m.tools.restrict_to_workspace != b.tools.restrict_to_workspace),
            (t.shell_enabled, m.tools.exec.enable != b.tools.exec.enable),
            (t.proxy, proxy_of(&self.proxy) != b.network.proxy),
        ];
        all.into_iter().filter(|(_, changed)| *changed).map(|(what, _)| what.to_string()).collect()
    }

    /// What is another on the Providers page, in words: which model chats would
    /// run on, whose key was typed, and what would be gone.
    fn changed_providers(&self, t: &Tr, st: &SettingsTr) -> Vec<String> {
        use punibot_core::config::{main_model, provider_label};
        let (d, was) = (&self.cfg.agents.defaults, &self.base.agents.defaults);
        let gone = |name: &str| st.taken_out.replace("{x}", name);
        let mut out = Vec::new();
        if d.model_preset != was.model_preset {
            out.extend(main_model(&self.cfg).map(|name| format!("{}: {name}", t.main_model)));
        }
        if d.utility_model != was.utility_model {
            let name = if d.utility_model.is_empty() { t.utility_model_same } else { d.utility_model.as_str() };
            out.push(format!("{}: {name}", t.utility_model));
        }
        let another = |name: &String, form: &ProviderEdit| {
            let one = from_forms(&BTreeMap::from([(name.clone(), form.clone())]));
            one.map_or(true, |now| differ(&now.get(name), &self.base.providers.get(name)))
        };
        out.extend(self.providers.iter().filter(|(name, form)| another(name, form)).map(|(name, _)| provider_label(name)));
        out.extend(self.base.providers.keys().filter(|name| !self.providers.contains_key(*name)).map(|name| gone(name)));
        out.extend(d.model_presets.iter().filter(|(name, preset)| differ(&Some(*preset), &was.model_presets.get(*name))).map(|(name, _)| name.clone()));
        out.extend(was.model_presets.keys().filter(|name| !d.model_presets.contains_key(*name)).map(|name| gone(name)));
        out.extend(self.new_model.values().chain([&self.new_api.label()]).map(|typed| typed.trim().to_string()).filter(|typed| !typed.is_empty()));
        out
    }

    /// What is typed and not saved, by section, in words.
    fn unsaved_names(&self, t: &Tr, lang: &Lang) -> Vec<String> {
        let st = SettingsTr::get(lang);
        let with = |what: &str, names: Vec<String>| if names.is_empty() { what.to_string() } else { format!("{what} ({})", names.join(", ")) };
        let mut out: Vec<String> = self
            .unsaved()
            .into_iter()
            .map(|tab| match tab {
                Tab::General => with(t.general, self.changed_general(t)),
                Tab::Providers => with(t.providers, self.changed_providers(t, st)),
                Tab::Rules => crate::rules_page::RulesTr::get(lang).nav.to_string(),
                Tab::Remote => crate::remote_page::RemoteTr::get(lang).nav.to_string(),
                Tab::Coding => t.coding_tab.to_string(),
                Tab::Voice => t.voice_tab.to_string(),
                _ => t.api_tab.to_string(),
            })
            .collect();
        let forms = [(t.channels, self.channels.unsaved()), (t.mcp, self.mcp.unsaved(st.server_new))];
        out.extend(forms.into_iter().filter(|(_, names)| !names.is_empty()).map(|(what, names)| with(what, names)));
        out
    }

    /// The row under every section: Save, Close, and what is not saved yet.
    fn footer(&mut self, ui: &mut egui::Ui, t: &Tr, lang: &Lang, rt: &Runtime, state: &Arc<AppState>, out: &mut Outcome) {
        use crate::icons::Icon;
        let (p, st) = (*crate::style::palette(ui), SettingsTr::get(lang));
        ui.horizontal(|ui| {
            if crate::style::primary_button(ui, Some(Icon::CHECK), t.save).clicked() && self.save_all(rt, state, t, lang) {
                out.config_saved = true;
            }
            if crate::style::secondary_button(ui, Some(Icon::X), t.close).clicked() {
                self.open = false;
            }
            let unsaved = self.unsaved_names(t, lang);
            // "Saved" counts until something is typed after it.
            if self.status.is_some() && *self.status_for.get_or_insert_with(|| unsaved.clone()) != unsaved {
                (self.status, self.status_for) = (None, None);
            }
            let words = if self.came_back { st.unsaved_left } else { st.unsaved };
            let (text, color) = match &self.status {
                Some(s) => (s.clone(), p.muted_fg),
                None if unsaved.is_empty() => return,
                None => (words.replace("{x}", &unsaved.join(", ")), p.warn),
            };
            if !unsaved.is_empty() && ui.link(RichText::new(st.discard).size(12.5)).clicked() {
                let live = rt.block_on(async { state.config.read().await.clone() });
                self.discard(live);
                (self.status, self.status_for) = (None, None);
                return;
            }
            ui.add(egui::Label::new(RichText::new(&text).color(color)).truncate()).on_hover_text(&text);
        });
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

    /// The page a lesson for "Hey PUNI" runs on.
    pub fn on_voice(&self) -> bool {
        self.tab == Tab::Voice
    }

    /// How "Hey PUNI" is doing, for the Voice page.
    pub fn set_wake(&mut self, mut view: crate::voice_page::WakeView) {
        // What came of a lesson is told once: it waits until the page shows it.
        view.learned = view.learned.or(self.voice.wake.learned);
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
                            self.model_lists.lock().unwrap().retain(|_, a| matches!(a.list, ModelList::Ready(_)));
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
                        let vi = prefs.language.is_vi();
                        self.rules_page.show(ui, rt_tr, vi, rt, state, &mut self.rules, &self.cfg);
                    }
                    Tab::Island => {}
                }
                ui.add_space(12.0);
            });
            let line = ui.available_rect_before_wrap();
            ui.painter().hline(line.x_range(), line.top(), egui::Stroke::new(1.0, p.border));
            ui.add_space(10.0);
            self.footer(ui, t, &prefs.language, rt, state, &mut out);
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
                if crate::style::released(&crate::style::slider(ui, &mut prefs.font_scale, 0.8..=1.6, 0.05, Some(2))) {
                    // Also when a theme had brought another one.
                    prefs.own_font_scale = None;
                    punibot_core::theme::text_size_is_the_owners();
                    out.look_changed = true;
                }
            });
            let mut touched = false;
            crate::style::field_row(ui, t.background, |ui| {
                if prefs.background_image.is_some() {
                    if crate::style::row_action(ui, crate::icons::Icon::X, t.remove, false).clicked() {
                        prefs.background_image = None;
                        touched = true;
                    }
                    if crate::style::released(&crate::style::slider(ui, &mut prefs.background_opacity, 0.03..=0.6, 0.0, None).on_hover_text(t.background_opacity)) {
                        touched = true;
                    }
                }
                if crate::style::row_action(ui, crate::icons::Icon::IMAGE, t.choose_image, false).clicked() {
                    if let Some(f) = rfd::FileDialog::new().add_filter("image", &["png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff"]).pick_file() {
                        let path = f.to_string_lossy().to_string();
                        // Tried here (a small one of it): the chat that shows it is
                        // behind this page.
                        prefs.background_failed = platform::load_image_rgba(&path, 64).is_none().then(|| path.clone());
                        prefs.background_image = Some(path);
                        touched = true;
                    }
                }
            });
            if touched {
                // Also in the state of the themes: none brings the old one back.
                punibot_core::theme::picture_is_the_owners();
                prefs.save();
            }
            if let Some(path) = prefs.background_failed.as_ref().filter(|bad| prefs.background_image.as_ref() == Some(*bad)) {
                let text = SettingsTr::get(&prefs.language).picture_failed.replace("{path}", path);
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(crate::style::palette(ui).warn)).wrap());
            }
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
                    if crate::style::released(&crate::style::slider(ui, &mut prefs.mascot_scale, 0.55..=3.00, 0.05, None)) {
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
            self.import_section(ui, t, &prefs.language, rt, state);
        });
    }

    /// Bring providers, channels, MCP servers, … over from nanobot's config.
    fn import_section(&mut self, ui: &mut egui::Ui, t: &Tr, lang: &Lang, rt: &Runtime, state: &Arc<AppState>) {
        use punibot_core::config::{import_from_nanobot, import_replaces, nanobot_config_path, preview_nanobot_import, save_config_with_backup};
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
                    // What of the owner's would be another after it is said beforehand.
                    if self.import_replaces.as_ref().is_none_or(|(of, at, _)| *of != self.import_choice || at.elapsed() > Duration::from_secs(3)) {
                        if let Ok(live) = state.config.try_read() {
                            let names = import_from_nanobot(&path, &live, self.import_choice).map(|next| import_replaces(&live, &next)).unwrap_or_default();
                            self.import_replaces = Some((self.import_choice, Instant::now(), names));
                        }
                    }
                    if let Some((_, _, names)) = &self.import_replaces {
                        let (p, st) = (*crate::style::palette(ui), SettingsTr::get(lang));
                        let (text, color) = if names.is_empty() { (st.import_replaces_none.to_string(), p.muted_fg) } else { (st.import_replaces.replace("{x}", &names.join(", ")), p.warn) };
                        ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).wrap());
                    }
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
                                self.follow(next);
                                let st = state.clone();
                                rt.spawn(async move {
                                    punibot_core::runtime::sync_channels_and_mcp(&st).await;
                                    punibot_core::gemini_api::sync(&st).await;
                                });
                                let mut said = t.import_done.replace("{path}", &backup.display().to_string());
                                // What had worked in nanobot does not stop here without a word.
                                let lacking = punibot_core::config::without_address(&self.base);
                                if choice.models && !lacking.is_empty() {
                                    let names: Vec<String> = lacking.iter().map(|n| punibot_core::config::provider_label(n)).collect();
                                    said = format!("{said}\n{}", t.import_no_address.replace("{names}", &names.join(", ")));
                                }
                                self.import_msg = Some(said);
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
        let mut out: HashSet<String> = self.providers.iter().filter(|(n, e)| e.is_ready(n)).map(|(n, _)| n.clone()).collect();
        for s in PROVIDER_SPECS.iter() {
            if punibot_core::config::key_in_env(s, None).is_some() {
                out.insert(s.name.to_string());
            }
        }
        out
    }

    /// The top of the Providers page: which model chats run on unless they
    /// pick another, and the one for small jobs.
    fn main_models_section(&mut self, ui: &mut egui::Ui, t: &Tr, lang: &Lang, eff: &Config) {
        let choices = punibot_core::config::model_choices(eff);
        let stray = self.stray_models(eff);
        let p = *crate::style::palette(ui);
        crate::style::section(ui, t.models_section, Some(choices.iter().filter(|c| c.provider != COMBO).count()), Some(t.models_section_help), |_| {}, |ui| {
            if choices.is_empty() {
                ui.label(RichText::new(t.provider_no_models).size(12.5).color(p.muted_fg));
                return;
            }
            // (A combo is nobody's: how many models it holds says more.)
            let words_for = |c: &punibot_core::config::ModelChoice| match c.provider == COMBO {
                true => format!("{} · {}", c.short(), t.models_count.replace("{n}", &punibot_core::config::combo_models(eff, &c.name).len().to_string())),
                false => format!("{} · {}", c.short(), punibot_core::config::provider_label(&c.provider)),
            };
            let label_of = |name: &str| {
                choices.iter().find(|c| c.name == name).map(words_for)
            };
            ui.spacing_mut().item_spacing.y = 2.0;
            let mut main = punibot_core::config::main_model(&self.cfg);
            crate::style::field_row(ui, t.main_model, |ui| {
                let label = main.as_deref().and_then(label_of).unwrap_or_else(|| Some(self.cfg.agents.defaults.model.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| t.choose_model.to_string()));
                crate::style::combo("main-model").selected_text(label).width((ui.available_width() * 0.62).min(300.0)).height(380.0).show_ui(ui, |ui| {
                    for c in &choices {
                        crate::style::menu_value(ui, &mut main, Some(c.name.clone()), words_for(c));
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
                        crate::style::menu_value(ui, &mut d.utility_model, c.name.clone(), words_for(c));
                    }
                });
            });
            ui.add(egui::Label::new(RichText::new(t.utility_model_help).size(12.0).color(p.muted_fg)).wrap());
            if stray.is_empty() {
                return;
            }
            let st = SettingsTr::get(lang);
            crate::style::row_rule(ui);
            ui.label(crate::style::strong(st.stray_models, 13.0).color(p.fg));
            for c in &stray {
                let gone = find_provider_spec(&c.provider).is_none() && !self.providers.contains_key(&c.provider);
                let words = if gone { st.stray_gone } else { st.stray_not_set_up };
                let words = words.replace("{model}", c.short()).replace("{provider}", &punibot_core::config::provider_label(&c.provider));
                ui.horizontal(|ui| {
                    if crate::style::row_action(ui, crate::icons::Icon::TRASH, t.remove, true).clicked() {
                        punibot_core::config::remove_model(&mut self.cfg, &c.name);
                    }
                    ui.add(egui::Label::new(RichText::new(words).size(12.5).color(if gone { p.warn } else { p.muted_fg })).wrap());
                });
            }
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
                    platform::open_url(punibot_core::oauth_chatgpt::USAGE_URL);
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
                                platform::open_url(&dc.verification_uri);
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
                                platform::open_url(&dc.verification_uri);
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
                        match punibot_core::oauth_chatgpt::login(&http, platform::open_url).await {
                            Ok(summary) => set(summary),
                            Err(e) => set(format!("{failed}: {e}")),
                        }
                    });
                }
                ("aizen", _) => {
                    rt.spawn(async move {
                        match punibot_core::oauth_aizen::start(&http).await {
                            Ok(pairing) => {
                                platform::open_url(&pairing.link);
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
                        match punibot_core::oauth::codex_login(&http, platform::open_url).await {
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
        let base = punibot_core::gemini_api::address(&self.api.host, self.api_port.trim());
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

    /// The address of a provider. (With the first letter the card moves up to
    /// those that are set up. The fields have names of their own, so that the
    /// keyboard goes along, and so does the view.)
    fn address_row(ui: &mut egui::Ui, t: &Tr, spec: Option<&ProviderSpec>, edit: &mut ProviderEdit) {
        ui.label(t.api_base);
        let default = if has_address(spec, None) { t.api_base_hint } else { t.api_base_needed };
        let hint = spec.map(|s| s.default_api_base).filter(|b| !b.is_empty()).unwrap_or(default);
        let field = ui.add(crate::style::line_edit(&mut edit.base).id_salt("address").hint_text(hint).desired_width(crate::style::fit(ui, 320.0)));
        if field.changed() {
            edit.changed = Some(Instant::now());
            edit.half_typed = !ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))));
            field.scroll_to_me(None);
        }
        // (Not `has_focus`: that ends when the owner looks something up in another window.)
        edit.half_typed &= ui.memory(|m| m.has_focus(field.id));
        ui.end_row();
    }

    /// What stands in place of the models while the address is missing.
    fn address_first(ui: &mut egui::Ui, t: &Tr, has_key: bool) {
        let p = *crate::style::palette(ui);
        ui.add_space(6.0);
        ui.label(RichText::new(t.address_first).size(13.0).color(p.warn));
        if has_key {
            ui.add(egui::Label::new(RichText::new(t.address_first_key).size(12.5).color(p.muted_fg)).wrap());
        }
    }

    fn provider_form(ui: &mut egui::Ui, t: &Tr, name: &str, edit: &mut ProviderEdit) {
        let spec = find_provider_spec(name);
        if spec.is_some_and(|s| s.backend == "gemini_web") {
            return Self::gemini_web_form(ui, t, edit);
        }
        let local = spec.is_some_and(|s| s.is_local);
        let bedrock = spec.is_some_and(|s| s.backend == "bedrock");
        // Where the owner has to say to whom the key goes, that comes first.
        let own_address = !has_address(spec, None);
        egui::Grid::new(("prov", name)).num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            if own_address {
                Self::address_row(ui, t, spec, edit);
            }
            if !local || spec.is_some_and(|s| !s.env_key.is_empty()) {
                ui.label(if bedrock { t.bedrock_key } else { t.api_key });
                if ui.add(crate::style::line_edit(&mut edit.key).id_salt("key").password(true).desired_width(crate::style::fit(ui, 320.0))).changed() {
                    edit.changed = Some(Instant::now());
                }
                ui.end_row();
            }
            if !own_address {
                Self::address_row(ui, t, spec, edit);
            }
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

    /// A provider can be used: a key or address ([`ProviderEdit::is_ready`]), a
    /// key in the environment, a model of a server on this PC, or a sign-in.
    fn provider_is_ready(&self, spec: Option<&ProviderSpec>, name: &str) -> bool {
        match spec {
            Some(s) if s.is_oauth => punibot_core::oauth::signed_in(name),
            Some(s) => self.providers.get(name).is_some_and(|e| e.is_ready(name)) || punibot_core::config::key_in_env(s, None).is_some() || punibot_core::config::local_in_use(&self.cfg, s),
            None => self.providers.get(name).is_some_and(|e| e.is_ready(name)),
        }
    }

    fn providers(&mut self, ui: &mut egui::Ui, t: &Tr, lang: &Lang, rt: &Runtime, state: &Arc<AppState>) {
        let eff = Arc::new(self.effective_cfg());
        self.main_models_section(ui, t, lang, &eff);
        self.combos_section(ui, t, &eff);
        let configured = self.configured_providers();
        let mut actions: Vec<ModelAction> = Vec::new();
        let count_of = |cfg: &Config, provider: &str| {
            cfg.agents.defaults.model_presets.values().filter(|m| punibot_core::config::resolve_provider_name(&eff, &m.provider, &m.model) == provider).count()
        };

        // The owner's own APIs first, each with its address, its key and its models.
        let own = self.custom_names();
        let mut remove = None;
        crate::style::section(ui, t.own_apis, Some(own.len()), Some(t.own_apis_help), |_| {}, |ui| {
            for name in own {
                let spec = find_provider_spec(&name);
                let ready = self.provider_is_ready(spec, &name);
                let n = count_of(&self.cfg, &name);
                let p = *crate::style::palette(ui);
                let place = self.place_of(&name);
                let job = provider_title(&p, &punibot_core::config::provider_label(&name), place.as_deref(), ready, n, t);
                crate::style::card(ui, |ui| {
                    crate::style::collapsing(job).id_salt(("custom", name.clone())).default_open(self.added.contains(&name)).show(ui, |ui| {
                        let edit = self.providers.get_mut(&name).unwrap();
                        Self::provider_form(ui, t, &name, edit);
                        let (settled, has_key) = (edit.settled(), !edit.key.trim().is_empty());
                        if !ready {
                            Self::address_first(ui, t, has_key);
                        } else {
                            let mut cat = Catalog {
                                lists: self.model_lists.clone(),
                                cfg: eff.clone(),
                                configured: configured.clone(),
                                settled,
                                rt,
                                state: state.clone(),
                                search: &mut self.model_search,
                            };
                            provider_models(ui, t, &name, &mut self.cfg, self.new_model.entry(name.clone()).or_default(), &mut cat, &mut actions);
                        }
                        ui.add_space(6.0);
                        if self.removing.as_deref() == Some(name.as_str()) {
                            match ask_removal(ui, t, SettingsTr::get(lang), &eff, &name) {
                                Some(true) => remove = Some(name.clone()),
                                Some(false) => self.removing = None,
                                None => {}
                            }
                        } else if crate::style::row_action(ui, crate::icons::Icon::TRASH, t.remove_api, true).clicked() {
                            // Its models go with it, which is said first.
                            if punibot_core::config::models_of(&eff, &name).is_empty() {
                                remove = Some(name.clone());
                            } else {
                                self.removing = Some(name.clone());
                            }
                        }
                    });
                });
            }
            self.new_api_form(ui, t);
        });
        if let Some(name) = remove {
            self.remove_endpoint(&name);
        }

        ui.add_space(6.0);
        crate::style::search_input(ui, "providers-search", &mut self.filter, t.search_providers, ui.available_width());
        ui.add_space(10.0);
        let needle = self.filter.trim().to_lowercase();
        let matches = |name: &str, label: &str| needle.is_empty() || name.contains(&needle) || label.to_lowercase().contains(&needle);
        let specs: Vec<&'static ProviderSpec> = PROVIDER_SPECS.iter().filter(|s| s.name != "custom" && s.settings_alias_for.is_empty() && matches(s.name, s.label)).collect();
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
                        if !ready && !has_address(Some(spec), None) {
                            let has_key = self.providers.get(spec.name).is_some_and(|e| !e.key.trim().is_empty());
                            Self::address_first(ui, t, has_key);
                        }
                        // A server on this PC lacks nothing but a model, and the
                        // first one makes it ready.
                        let local = spec.is_local && has_address(Some(spec), None);
                        if !ready && local {
                            ui.add_space(6.0);
                            let how = t.local_first.replace("{name}", spec.label).replace("{url}", spec.default_api_base);
                            ui.add(egui::Label::new(RichText::new(how).size(12.5).color(p.muted_fg)).wrap());
                        }
                        if (ready || local) && !spec.transcription_only {
                            let mut cat = Catalog {
                                lists: self.model_lists.clone(),
                                cfg: eff.clone(),
                                configured: configured.clone(),
                                settled: self.providers.get(spec.name).is_none_or(ProviderEdit::settled),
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
                ModelAction::Add { provider, model } => self.add_model(&provider, &model),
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
                            (self.status, self.status_for) = (Some(t.saved.to_string()), None);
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
    }

    /// Where one of the owner's APIs is, for its title. Of two at the same place the
    /// end of the key tells which one it is.
    fn place_of(&self, name: &str) -> Option<String> {
        let host = |e: &ProviderEdit| {
            let address = punibot_core::config::api_address(&e.base)?;
            Some(address.split_once("://").map_or(address.as_str(), |(_, rest)| rest).split('/').next().unwrap_or_default().to_string())
        };
        let mine = self.providers.get(name)?;
        let place = host(mine)?;
        let twins = self.custom_names().iter().filter(|n| self.providers.get(*n).and_then(host).as_ref() == Some(&place)).count() > 1;
        let key: Vec<char> = mine.key.trim().chars().collect();
        Some(if twins && key.len() >= 12 { format!("{place} · …{}", key[key.len() - 4..].iter().collect::<String>()) } else { place })
    }

    /// The fields for one more API of the owner's.
    fn new_api_form(&mut self, ui: &mut egui::Ui, t: &Tr) {
        let p = *crate::style::palette(ui);
        ui.add_space(8.0);
        ui.label(crate::style::strong(t.add_api, 14.0).color(p.fg));
        ui.add_space(4.0);
        let ready = self.new_api_as();
        let mut enter = false;
        egui::Grid::new("new-api").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            let suggested = ready.as_ref().map_or(t.endpoint_name, |(name, _)| name.as_str()).to_string();
            let api = &mut self.new_api;
            for (label, value, hint, secret) in [(t.api_link, &mut api.base, "https://…/v1", false), (t.api_key, &mut api.key, "sk-…", true), (t.endpoint_label, &mut api.name, suggested.as_str(), false)] {
                ui.label(label);
                let field = ui.add(crate::style::line_edit(value).id_salt(("new-api", label)).password(secret).hint_text(hint).desired_width(crate::style::fit(ui, 320.0)));
                enter |= field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.end_row();
            }
        });
        ui.add_space(4.0);
        let clicked = ui.add_enabled_ui(ready.is_some(), |ui| crate::style::primary_button(ui, Some(crate::icons::Icon::PLUS), t.add_api).clicked()).inner;
        if (clicked || enter) && ready.is_some() {
            self.add_api();
        }
        // What is missing, once something is typed.
        if ready.is_none() && !self.new_api.is_empty() {
            let named = !self.new_api.name.trim().is_empty() && punibot_core::config::api_address(&self.new_api.base).is_some();
            ui.label(RichText::new(if named { t.api_name_taken } else { t.api_link_first }).size(12.5).color(p.muted_fg));
        }
    }
}

/// Asks whether to remove an endpoint with its models, and says what becomes of
/// the main model. `None`: no answer yet.
fn ask_removal(ui: &mut egui::Ui, t: &Tr, st: &SettingsTr, eff: &Config, name: &str) -> Option<bool> {
    let p = *crate::style::palette(ui);
    let mut models = punibot_core::config::models_of(eff, name);
    let main = punibot_core::config::main_model(eff);
    let mut after = eff.clone();
    punibot_core::config::remove_endpoint(&mut after, name);
    let mut words = st.endpoint_with_models.replace("{name}", name).replace("{n}", &models.len().to_string()).replace("{models}", &models.join(", "));
    // Combos that held nothing else go as well.
    models = eff.agents.defaults.model_presets.iter().filter(|(n, p)| !p.combo.is_empty() && !after.agents.defaults.model_presets.contains_key(*n)).map(|(n, _)| n.clone()).collect();
    if !models.is_empty() {
        words.push(' ');
        words.push_str(&st.endpoint_combos.replace("{combos}", &models.join(", ")));
    }
    let next = punibot_core::config::main_model(&after);
    if main.is_some() && next != main {
        words.push(' ');
        words.push_str(&next.map_or_else(|| st.endpoint_no_main.to_string(), |m| st.endpoint_new_main.replace("{model}", &m)));
    }
    ui.add(egui::Label::new(RichText::new(words).size(13.0).color(p.warn)).wrap());
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let yes = crate::style::row_action(ui, crate::icons::Icon::TRASH, t.remove, true).clicked();
        let no = crate::style::secondary_button(ui, None, t.cancel).clicked();
        (yes || no).then_some(yes)
    })
    .inner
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
        merged(&base, &mine, &live, true)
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

    /// PUNI with these settings, and nothing that runs behind it.
    fn puni(cfg: &Config) -> (Arc<AppState>, Runtime) {
        let state = AppState::new(cfg.clone(), punibot_core::db::DbStore::open(std::path::Path::new(":memory:")).unwrap());
        (state.clone(), Runtime::of(state))
    }

    fn live(rt: &Runtime, state: &Arc<AppState>) -> Config {
        rt.block_on(async { state.config.read().await.clone() })
    }

    /// An endpoint is removed and saved: its models go with it (until 0.7.2 the
    /// main one stayed, and the chat went to OpenAI).
    #[test]
    fn an_endpoint_takes_its_models_along() {
        use punibot_core::config::{add_model, main_model, resolve_model_runtime, set_main_model};
        let mut cfg = opened();
        cfg.providers.insert("my-gateway".into(), ProviderConfig { api_base: Some("http://127.0.0.1:9/v1".into()), ..Default::default() });
        let house = add_model(&mut cfg, "my-gateway", "house-model");
        set_main_model(&mut cfg, &house);
        let (state, rt) = puni(&cfg);
        let ctx = a_window();
        let mut win = SettingsWindow::new(cfg);
        // Asked first: how many, and which one takes over.
        let eff = win.effective_cfg();
        let said = drawn(&ctx, Vec::new(), |ui| assert_eq!(ask_removal(ui, &Tr::EN, &SettingsTr::EN, &eff, "my-gateway"), None)).join(" ");
        assert!(said.contains("its 1 models: house-model") && said.contains("The main model will be a."), "{said}");
        assert!(win.stray_models(&eff).is_empty());
        win.remove_endpoint("my-gateway");
        assert_eq!(win.unsaved(), [Tab::Providers]);
        win.save(&rt, &state, &Lang::En).unwrap();
        let now = live(&rt, &state);
        assert!(!now.providers.contains_key("my-gateway") && !now.agents.defaults.model_presets.contains_key(&house));
        assert_eq!(main_model(&now).as_deref(), Some("a"));
        assert_eq!(resolve_model_runtime(&now, Some(&house)).provider_name, "openai", "the chat that was on it");

        // What 0.7.2 left behind is named on top, and can be removed there.
        let mut old = opened();
        let orphan = add_model(&mut old, "gone_gw", "house-model");
        set_main_model(&mut old, &orphan);
        let mut win = SettingsWindow::new(old);
        let eff = win.effective_cfg();
        assert_eq!(win.stray_models(&eff).iter().map(|c| c.name.clone()).collect::<Vec<_>>(), [orphan.clone()]);
        let said = drawn(&ctx, Vec::new(), |ui| win.main_models_section(ui, &Tr::EN, &Lang::En, &eff)).join(" ");
        assert!(said.contains("house-model: gone_gw is gone from PUNI"), "{said}");
        punibot_core::config::remove_model(&mut win.cfg, &orphan);
        assert!(win.stray_models(&win.effective_cfg()).is_empty() && main_model(&win.cfg).as_deref() == Some("a"));
    }

    /// As many APIs as the owner has, each with its own address, key and models: until
    /// 0.7.2 the card "Custom" took one, and the way to more stood at the very end.
    #[test]
    fn each_of_several_apis_keeps_its_own_key_and_models() {
        use punibot_core::config::{add_model, resolve_model_runtime};
        let mut cfg = opened();
        cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some("https://one.example/v1".into()), api_key: Some("key-of-one".into()), ..Default::default() });
        let first = add_model(&mut cfg, "custom", "gpt-5");
        let (state, rt) = puni(&cfg);
        let mut win = SettingsWindow::new(cfg);
        let add = |win: &mut SettingsWindow, base: &str, key: &str, name: &str| {
            win.new_api = NewApi { base: base.into(), key: key.into(), name: name.into() };
            win.add_api()
        };
        // The same place with two keys, and one that is named.
        assert!(add(&mut win, " https://api.kaiz.vn/v1/chat/completions ", "sk-aaaaaaaaaaaa1111", "") && win.new_api.is_empty());
        assert!(add(&mut win, "api.kaiz.vn/v1", "sk-bbbbbbbbbbbb2222", ""));
        assert!(add(&mut win, "http://127.0.0.1:8000/v1", "", "Máy nhà"));
        assert!(!add(&mut win, "https://x.example/v1", "k", "openai") && !add(&mut win, "https://x.example/v1", "k", "Kaiz") && !add(&mut win, "", "k", ""));
        win.new_api = NewApi::default();
        assert_eq!(win.custom_names(), ["custom", "kaiz", "kaiz_2", "máy_nhà"]);
        for provider in ["kaiz", "kaiz_2", "máy_nhà"] {
            win.add_model(provider, "gpt-5");
            win.add_model(provider, "qwen/qwen3");
        }
        let (ctx, eff) = (a_window(), win.effective_cfg());
        let said = drawn(&ctx, Vec::new(), |ui| win.providers(ui, &Tr::EN, &Lang::En, &rt, &state)).join(" ");
        for part in ["Your own APIs", "api.kaiz.vn · …1111", "api.kaiz.vn · …2222", "one.example", "Add an API"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(!said.contains("aaaa1111") && eff.providers.len() >= 4);
        win.save(&rt, &state, &Lang::En).unwrap();
        // Every model goes to its own place with its own key.
        let now = live(&rt, &state);
        let goes = |preset: &str| {
            let r = resolve_model_runtime(&now, Some(preset));
            (r.api_base, r.api_key, r.model)
        };
        let to = |base: &str, key: &str, model: &str| (base.to_string(), key.to_string(), model.to_string());
        assert_eq!(goes(&first), to("https://one.example/v1", "key-of-one", "gpt-5"));
        let of = |provider: &str| punibot_core::config::models_of(&now, provider).iter().map(|n| goes(n)).collect::<Vec<_>>();
        assert_eq!(of("kaiz"), [to("https://api.kaiz.vn/v1", "sk-aaaaaaaaaaaa1111", "gpt-5"), to("https://api.kaiz.vn/v1", "sk-aaaaaaaaaaaa1111", "qwen/qwen3")]);
        assert_eq!(of("kaiz_2").len(), 2);
        assert!(of("kaiz_2").iter().all(|(base, key, _)| base == "https://api.kaiz.vn/v1" && key == "sk-bbbbbbbbbbbb2222"));
        assert!(of("máy_nhà").iter().all(|(base, key, _)| base == "http://127.0.0.1:8000/v1" && key.is_empty()));
        // An id that begins with the name of its API goes out whole.
        win.add_model("kaiz", "kaiz/deepseek-ai/x");
        win.add_model("kaiz", "kaiz/deepseek-ai/x");
        win.save(&rt, &state, &Lang::En).unwrap();
        let now = live(&rt, &state);
        assert_eq!(punibot_core::config::models_of(&now, "kaiz").len(), 3);
        assert_eq!(resolve_model_runtime(&now, Some("x")).model, "kaiz/deepseek-ai/x");
        assert!(punibot_core::config::model_choices(&now).iter().any(|c| c.provider == "kaiz" && c.short() == "kaiz/deepseek-ai/x"));
        // The old one goes like the others, and its form is there for the next.
        win.remove_endpoint("custom");
        assert!(!win.custom_names().contains(&"custom".to_string()) && win.providers.contains_key("custom"));
        win.save(&rt, &state, &Lang::En).unwrap();
        assert!(!live(&rt, &state).providers.contains_key("custom") && !live(&rt, &state).agents.defaults.model_presets.contains_key(&first));
    }

    /// What is pasted as an address, and the name an API gets from it.
    #[test]
    fn an_api_is_known_by_its_address() {
        use punibot_core::config::{api_address, name_for_api};
        for (typed, address, name) in [
            ("https://api.kaiz.vn/v1", "https://api.kaiz.vn/v1", "kaiz"), (" api.kaiz.vn/v1/ ", "https://api.kaiz.vn/v1", "kaiz"), ("https://my-gate.workers.dev/v1/chat/completions", "https://my-gate.workers.dev/v1", "my_gate"),
            ("localhost:8000/v1", "http://localhost:8000/v1", "localhost_8000"), ("http://192.168.1.5:1234/v1", "http://192.168.1.5:1234/v1", "192_168_1_5_1234"), ("172.20.0.3:8000/v1", "http://172.20.0.3:8000/v1", "172_20_0_3_8000"), ("may-chu:8000/v1", "http://may-chu:8000/v1", "may_chu"),
            // Names PUNI has for providers of its own.
            ("https://api.deepseek.com", "https://api.deepseek.com", "api_deepseek_com"), ("https://api.openai.com/v1", "https://api.openai.com/v1", "api_openai_com"),
        ] {
            let there = api_address(typed).unwrap();
            assert_eq!((there.as_str(), name_for_api(&there, |_| false).as_str()), (address, name), "{typed}");
            assert_eq!(name_for_api(&there, |n| n == name || n == format!("{name}_2")), format!("{name}_3"));
        }
        assert_eq!(api_address("https://${GATE}/v1").as_deref(), Some("https://${GATE}/v1"));
        for typed in ["", "sk-abc", "ftp://a.vn/v1", "https://"] {
            assert_eq!(api_address(typed), None, "{typed}");
        }
    }

    /// Models are picked one after the other from the list of an API, which stays open.
    #[test]
    fn several_models_are_picked_in_one_go() {
        let cfg = opened();
        let (state, rt) = puni(&cfg);
        let mut win = SettingsWindow::new(cfg);
        win.new_api = NewApi { base: "http://127.0.0.1:9/v1".into(), key: "k".into(), name: "nha".into() };
        assert!(win.add_api());
        let ids = ["nha/one", "two", "three"].map(String::from).to_vec();
        win.model_lists.lock().unwrap().insert("nha".into(), Asked { with: (Some("http://127.0.0.1:9/v1".into()), Some("k".into())), list: ModelList::Ready(ids) });
        let ctx = a_window();
        let frame = |win: &mut SettingsWindow, events: Vec<egui::Event>| placed(&ctx, events, |ui| win.providers(ui, &Tr::EN, &Lang::En, &rt, &state));
        let click = |win: &mut SettingsWindow, text: &str| clicked(win, text, &frame);
        click(&mut win, "Pick from 3 models");
        for id in ["nha/one", "two", "three"] {
            click(&mut win, id);
        }
        let mine: Vec<String> = punibot_core::config::model_choices(&win.effective_cfg()).into_iter().filter(|c| c.provider == "nha").map(|c| c.short().to_string()).collect();
        assert_eq!(mine, ["nha/one", "three", "two"]);
        // One that is there already is not added again.
        click(&mut win, "two");
        assert_eq!(punibot_core::config::models_of(&win.effective_cfg(), "nha").len(), 3);
    }

    /// A combo is made, filled and put in order with the mouse, and every chat can run on it.
    #[test]
    fn a_combo_is_put_together_by_hand() {
        use punibot_core::config::{combo_models, main_model, model_choices, resolve_model_runtime};
        let cfg = opened();
        let (state, rt) = puni(&cfg);
        let mut win = SettingsWindow::new(cfg);
        let ctx = a_window();
        let frame = |win: &mut SettingsWindow, events: Vec<egui::Event>| placed(&ctx, events, |ui| { let eff = win.effective_cfg(); win.combos_section(ui, &Tr::EN, &eff) });
        win.new_combo = "Ngày thường".into();
        clicked(&mut win, "Make a combo", &frame);
        let of = |win: &SettingsWindow| combo_models(&win.cfg, "Ngày thường");
        assert_eq!((of(&win), win.new_combo.as_str()), (vec!["a".to_string()], ""));
        clicked(&mut win, "Add models to the combo", &frame);
        let b = frame(&mut win, Vec::new()).into_iter().rev().map(|(_, t)| t).find(|t| t.starts_with("b · ")).unwrap();
        clicked(&mut win, &b, &frame);
        assert_eq!(of(&win), ["a", "b"]);
        // Once more takes it out again; the last one stays.
        clicked(&mut win, &b, &frame);
        assert_eq!(of(&win), ["a"]);
        clicked(&mut win, &b, &frame);
        clicked(&mut win, "Make it the main model", &frame);
        assert_eq!((main_model(&win.cfg).as_deref(), win.unsaved()), (Some("Ngày thường"), vec![Tab::Providers]));
        assert!(win.stray_models(&win.effective_cfg()).iter().all(|c| c.provider != COMBO));
        win.save(&rt, &state, &Lang::En).unwrap();
        let now = live(&rt, &state);
        let chain = punibot_core::runner::model_chain(&now, None);
        assert_eq!(chain.iter().map(|r| r.preset_name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!((resolve_model_runtime(&now, None).combo.as_str(), model_choices(&now)[0].name.as_str()), ("Ngày thường", "Ngày thường"));
        // Its models stand with their providers as before, and it is no model of any of them.
        let said = drawn(&ctx, Vec::new(), |ui| win.providers(ui, &Tr::EN, &Lang::En, &rt, &state)).join(" ");
        assert!(said.contains("Model combos") && said.contains("Ngày thường"), "{said}");
    }

    /// Clicks on `text` in what `frame` draws.
    fn clicked(win: &mut SettingsWindow, text: &str, frame: &dyn Fn(&mut SettingsWindow, Vec<egui::Event>) -> Vec<(egui::Pos2, String)>) {
        // (A menu needs a frame to find its size.)
        let mut said = Vec::new();
        (0..3).for_each(|_| said = frame(win, Vec::new()));
        let at = said.iter().rev().find(|(_, t)| t == text).unwrap_or_else(|| panic!("{text}: {said:?}")).0;
        let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        frame(win, vec![egui::Event::PointerMoved(at)]);
        frame(win, vec![button(true)]);
        frame(win, vec![button(false)]);
    }

    /// The big button under every section: until 0.7.2 it said "Saved" and left
    /// out what stood in the forms of the channels and MCP servers.
    #[test]
    fn save_saves_every_form_or_names_it() {
        let (t, en) = (&Tr::EN, Lang::En);
        let mut cfg = opened();
        cfg.channels.insert("telegram".into(), serde_json::json!({ "enabled": false, "allowFrom": ["me"] }));
        let fs = serde_json::json!({ "command": "npx", "disabled": true });
        cfg.tools.mcp_servers.insert("fs".into(), fs.clone());
        let (state, rt) = puni(&cfg);
        let mut win = SettingsWindow::new(cfg.clone());
        assert!(win.unsaved_names(t, &en).is_empty());
        win.channels.type_into(&cfg, "telegram", "token", "bot-1");
        win.channels.type_into(&cfg, "discord", "enabled", "true");
        win.mcp.type_into(&fs, "fs", r#"{ "command": "npx", "disabled": true, "args": ["x"] }"#, "node");
        win.new_model.insert("openai".into(), "gpt-x".into());
        win.new_api = NewApi { name: "openai".into(), base: "https://a.example/v1".into(), ..Default::default() };
        assert_eq!(win.unsaved_names(t, &en), ["Providers (gpt-x, openai)", "Channels (Discord, Telegram)", "MCP (fs, new server)"]);

        assert!(win.save_all(&rt, &state, t, &en));
        let now = live(&rt, &state);
        assert_eq!(now.channels["telegram"], serde_json::json!({ "enabled": false, "allowFrom": ["me"], "token": "bot-1" }));
        assert_eq!((now.tools.mcp_servers["fs"]["args"][0].as_str(), now.agents.defaults.model_presets.contains_key("gpt-x")), (Some("x"), true));
        // What could not be saved is named, with the reason, and stays in its form.
        assert!(!now.channels.contains_key("discord") && now.tools.mcp_servers.len() == 1);
        let said = win.status.clone().unwrap();
        for word in ["Saved, except", "Discord: Missing: token", "new server: its name", "the API openai"] {
            assert!(said.contains(word), "{word}: {said}");
        }
        assert!(!said.contains("Telegram") && !said.contains("fs:"), "{said}");
        assert_eq!(win.unsaved_names(t, &en), ["Providers (openai)", "Channels (Discord)", "MCP (new server)"]);

        // Now all of it is right: that is "Saved", until something is typed again.
        win.new_api = NewApi { name: "my gateway".into(), base: "https://a.example/v1".into(), ..Default::default() };
        win.channels.type_into(&now, "discord", "enabled", "false");
        win.mcp.discard();
        assert!(win.save_all(&rt, &state, t, &en) && win.status.as_deref() == Some("Saved"));
        assert!(live(&rt, &state).providers.contains_key("my_gateway") && win.unsaved_names(t, &en).is_empty());
        let (ctx, mut out) = (a_window(), Outcome::default());
        let mut foot = |win: &mut SettingsWindow| drawn(&ctx, Vec::new(), |ui| win.footer(ui, t, &en, &rt, &state, &mut out)).join(" ");
        assert!(foot(&mut win).contains("Saved"));
        win.cfg.tts.wake = !win.cfg.tts.wake;
        let said = foot(&mut win);
        assert!(said.contains("Not saved: Voice") && said.contains("Discard changes"), "{said}");
    }

    /// Another proxy is saved, and an MCP server that goes through it hears of it:
    /// until 0.7.2 even "Reconnect" went on with the old one. No other Save starts a
    /// server that has failed.
    #[test]
    fn a_changed_proxy_reaches_the_mcp_servers() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        // It counts who comes, and turns everybody away.
        let a_proxy = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let seen = Arc::new(AtomicUsize::new(0));
            let count = seen.clone();
            std::thread::spawn(move || {
                while let Ok((mut sock, _)) = listener.accept() {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = sock.read(&mut [0u8; 4096]);
                    let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            });
            (address, seen)
        };
        let ((old, at_old), (new, at_new)) = (a_proxy(), a_proxy());
        let mut cfg = opened();
        cfg.network.proxy = Some(old);
        cfg.tools.mcp_servers.insert("far".into(), serde_json::json!({ "url": "http://mcp.invalid/mcp", "useProxy": true }));
        let (state, rt) = puni(&cfg);
        rt.block_on(state.mcp.sync_from_config(&state.http, &cfg));
        let before = at_old.load(Ordering::SeqCst);
        assert!(before > 0, "it is reached through the proxy");

        let mut win = SettingsWindow::new(cfg);
        win.cfg.tts.wake = !win.cfg.tts.wake;
        win.save(&rt, &state, &Lang::En).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(at_old.load(Ordering::SeqCst), before);
        win.proxy = new;
        win.save(&rt, &state, &Lang::En).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while at_new.load(Ordering::SeqCst) == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let came = at_new.load(Ordering::SeqCst);
        assert!(came > 0);
        rt.block_on(state.mcp.reconnect("far"));
        assert!(at_new.load(Ordering::SeqCst) > came && at_old.load(Ordering::SeqCst) == before);
    }

    /// A chat channel that goes through the proxy hears of it as well, and does not
    /// wait for the MCP servers: until 0.7.2 the bot was silent until PUNI was
    /// started again. One that does not use it goes on.
    #[test]
    fn a_changed_proxy_reaches_the_channels() {
        use punibot_core::channels::{async_trait, register_driver, Channel, ChannelContext, ChannelFactory, Outbound, SendError, Stop};
        /// Every start: which channel, and the proxy it was given.
        type Starts = Arc<Mutex<Vec<(&'static str, Option<String>)>>>;
        struct Bot;
        struct Maker(&'static str, Starts);
        #[async_trait]
        impl Channel for Bot {
            async fn run(self: Arc<Self>, mut stop: Stop) -> Result<(), String> {
                stop.wait().await;
                Ok(())
            }
            async fn send(&self, _msg: &Outbound) -> Result<(), SendError> {
                Ok(())
            }
        }
        #[async_trait]
        impl ChannelFactory for Maker {
            fn name(&self) -> &'static str {
                self.0
            }
            fn create(&self, ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
                self.1.lock().unwrap().push((self.0, ctx.proxy_url()));
                Ok(Arc::new(Bot))
            }
            async fn verify(&self, _ctx: &ChannelContext) -> Result<String, String> {
                Ok(String::new())
            }
        }
        // It takes connections and never answers: the MCP server behind it keeps one waiting.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (old, new) = ("http://127.0.0.1:9".to_string(), format!("http://{}", silent.local_addr().unwrap()));
        let (starts, mut cfg) = (Starts::default(), opened());
        cfg.network.proxy = Some(old.clone());
        cfg.tools.mcp_servers.insert("slow".into(), serde_json::json!({ "url": "http://mcp.invalid/mcp", "useProxy": true }));
        for (name, uses) in [("far-bot", true), ("near-bot", false)] {
            register_driver(Arc::new(Maker(name, starts.clone())));
            cfg.channels.insert(name.into(), serde_json::json!({ "enabled": true, "useProxy": uses }));
        }
        // (Beside the channels.)
        cfg.channels.insert("sendProgress".into(), true.into());
        let (state, rt) = puni(&cfg);
        rt.block_on(state.channels.sync_all(&state, &cfg));

        let mut win = SettingsWindow::new(cfg);
        win.proxy = new.clone();
        win.save(&rt, &state, &Lang::En).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while starts.lock().unwrap().len() < 3 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*starts.lock().unwrap(), [("far-bot", Some(old)), ("near-bot", None), ("far-bot", Some(new))]);
    }

    /// A click on a chat closes the window: what was typed is there when it opens
    /// again, over what has changed meanwhile.
    #[test]
    fn what_was_typed_outlives_the_window() {
        let mut win = SettingsWindow::new(opened());
        assert!(win.unsaved().is_empty() && !win.came_back);
        win.proxy = "http://127.0.0.1:1".into();
        win.providers.get_mut("openai").unwrap().key = "sk-typed".into();
        win.providers.get_mut("groq").unwrap().body = "{ half".into();
        win.cfg.tts.wake = !win.cfg.tts.wake;
        win.api_port = "1234".into();
        win.remote.device_name = "PC".into();
        assert_eq!(win.unsaved(), [Tab::General, Tab::Providers, Tab::Remote, Tab::Voice, Tab::Api]);
        let wake = win.cfg.tts.wake;
        drop(win);

        let mut live = opened();
        punibot_core::config::set_main_model(&mut live, "b");
        live.providers.insert("gemini_web".into(), ProviderConfig { api_key: Some("renewed".into()), ..Default::default() });
        let mut win = SettingsWindow::new(live.clone());
        assert!(win.came_back);
        assert_eq!((win.proxy.as_str(), win.providers["openai"].key.as_str(), win.providers["groq"].body.as_str()), ("http://127.0.0.1:1", "sk-typed", "{ half"));
        assert_eq!((win.cfg.tts.wake, win.api_port.as_str(), win.remote.device_name.as_str()), (wake, "1234", "PC"));
        assert_eq!((punibot_core::config::main_model(&win.cfg).as_deref(), win.providers["gemini_web"].key.as_str()), (Some("b"), "renewed"));
        // An import goes on in the same window.
        live.providers.insert("deepseek".into(), ProviderConfig { api_key: Some("sk-d".into()), ..Default::default() });
        win.follow(live.clone());
        assert_eq!((win.providers["deepseek"].key.as_str(), win.providers["openai"].key.as_str()), ("sk-d", "sk-typed"));
        // Given up, it is gone.
        win.discard(live.clone());
        assert!(win.unsaved().is_empty() && win.providers["openai"].key == "sk-1" && win.providers["groq"].body.is_empty());
        drop(win);
        assert!(!SettingsWindow::new(live).came_back);
    }

    /// The owner types a key, leaves, and later saves the right one: the first is
    /// never heard of again.
    #[test]
    fn what_is_older_than_the_last_save_stays_away() {
        let (state, rt) = puni(&opened());
        let open = || SettingsWindow::new(live(&rt, &state));
        let wrong = |win: &mut SettingsWindow| {
            win.discard(live(&rt, &state));
            win.providers.get_mut("openai").unwrap().key = "sk-wrong".into();
            win.channels.type_into(&live(&rt, &state), "telegram", "token", "bot-wrong");
        };
        let mut win = open();
        wrong(&mut win);
        drop(win);
        let mut win = open();
        assert_eq!(win.unsaved_names(&Tr::EN, &Lang::En), ["Providers (OpenAI)", "Channels (Telegram)"]);
        win.providers.get_mut("openai").unwrap().key = "sk-right".into();
        win.channels.type_into(&live(&rt, &state), "telegram", "token", "bot-right");
        assert!(win.save_all(&rt, &state, &Tr::EN, &Lang::En));
        drop(win);
        let mut win = open();
        assert!(!win.came_back && win.providers["openai"].key == "sk-right");
        assert!(win.save_all(&rt, &state, &Tr::EN, &Lang::En));
        // Also when the older window goes after the newer one was made.
        let mut older = open();
        wrong(&mut older);
        let newer = open();
        drop(older);
        drop(newer);
        let mut win = open();
        assert!(!win.came_back && win.save_all(&rt, &state, &Tr::EN, &Lang::En));
        // And when the right one was saved elsewhere while the wrong one waited.
        wrong(&mut win);
        win.providers.get_mut("openai").unwrap().body = "{ half".into();
        drop(win);
        rt.block_on(async { state.config.write().await.providers.get_mut("openai").unwrap().api_key = Some("sk-newer".into()) });
        let mut win = open();
        assert_eq!((win.providers["openai"].key.as_str(), win.providers["openai"].body.as_str()), ("sk-newer", "{ half"));
        win.discard(live(&rt, &state));
        assert_eq!(live(&rt, &state).channels["telegram"]["token"], "bot-right");
    }

    /// Settings are left with a model chosen and an endpoint removed. Then another
    /// model is picked under the composer, and later something else is saved.
    #[test]
    fn a_save_carries_out_nothing_that_was_given_up() {
        use punibot_core::config::{add_model, main_model, set_main_model};
        let mut cfg = opened();
        cfg.providers.insert("gw".into(), ProviderConfig { api_key: Some("gw-1".into()), api_base: Some("http://127.0.0.1:9/v1".into()), ..Default::default() });
        let house = add_model(&mut cfg, "gw", "house-model");
        cfg.agents.defaults.utility_model = house.clone();
        cfg.network.proxy = Some("http://127.0.0.1:1".into());
        let c = add_model(&mut cfg, "openai", "c");
        let combo = punibot_core::config::add_combo(&mut cfg, "", &[house.clone(), "a".into(), c.clone()]).unwrap();
        let (state, rt) = puni(&cfg);
        let open = || SettingsWindow::new(live(&rt, &state));

        // Chosen and left: it is there again, and the footer says what it is.
        let mut win = open();
        set_main_model(&mut win.cfg, "b");
        win.cfg.tools.exec.enable = !win.cfg.tools.exec.enable;
        drop(win);
        let win = open();
        assert_eq!(main_model(&win.cfg).as_deref(), Some("b"));
        assert_eq!(win.unsaved_names(&Tr::EN, &Lang::En), ["General (Let the agent run shell commands)", "Providers (Main model: b)"]);
        drop(win);
        // Another one was picked in the chat since: that one counts.
        rt.block_on(async { set_main_model(&mut *state.config.write().await, &c) });
        let mut win = open();
        assert_eq!((main_model(&win.cfg).as_deref(), win.unsaved()), (Some("c"), vec![Tab::General]));
        win.discard(live(&rt, &state));

        // Removed and emptied, seen in the footer, and given up with "Close".
        win.remove_endpoint("gw");
        win.providers.get_mut("openai").unwrap().key.clear();
        win.proxy.clear();
        win.cfg.agents.defaults.model_presets.get_mut("a").unwrap().max_tokens = 5_000;
        let said = win.unsaved_names(&Tr::EN, &Lang::En).join(" ");
        for word in ["Network proxy", "Model for small jobs: Same as the chat", "OpenAI", "gw removed", "house-model removed"] {
            assert!(said.contains(word), "{word}: {said}");
        }
        drop(win);
        let mut win = open();
        assert_eq!(win.unsaved_names(&Tr::EN, &Lang::En), ["Providers (a)"], "what was typed is there");
        win.cfg.tts.wake = !win.cfg.tts.wake;
        win.save(&rt, &state, &Lang::En).unwrap();
        let now = live(&rt, &state);
        assert_eq!((now.providers["gw"].api_key.as_deref(), now.providers["openai"].api_key.as_deref()), (Some("gw-1"), Some("sk-1")));
        assert!(now.agents.defaults.model_presets.contains_key(&house) && now.agents.defaults.utility_model == house);
        assert_eq!(punibot_core::config::combo_models(&now, &combo), [house.as_str(), "a", c.as_str()]);
        assert_eq!((main_model(&now).as_deref(), now.network.proxy.as_deref()), (Some("c"), Some("http://127.0.0.1:1")));
        assert_eq!((now.agents.defaults.model_presets["a"].max_tokens, now.tts.wake), (5_000, win.cfg.tts.wake));

        // In one window a removal is carried out as ever.
        win.remove_endpoint("gw");
        win.save(&rt, &state, &Lang::En).unwrap();
        assert!(!live(&rt, &state).providers.contains_key("gw"));
    }

    /// The local API server, the rules and Remote have fields of their own.
    #[test]
    fn a_field_that_was_set_since_is_not_typed_over() {
        let mut win = SettingsWindow::new(opened());
        (win.api.api_key, win.api.host, win.api_port) = ("typed".into(), "0.0.0.0".into(), "1234".into());
        (win.rules.max_rewrites, win.rules.fallback) = (3, "typed".into());
        (win.remote.discoverable, win.remote.device_name) = (false, "typed".into());
        drop(win);
        let mut live = opened();
        let mut api = punibot_core::gemini_api::Settings::from_config(&live);
        api.api_key = "newer".into();
        api.write(&mut live);
        let mut remote = punibot_core::remote::Settings::from_config(&live);
        remote.device_name = "newer".into();
        remote.write(&mut live);
        let mut win = SettingsWindow::new(live.clone());
        assert_eq!((win.api.api_key.as_str(), win.api.host.as_str(), win.api_port.as_str()), ("newer", "0.0.0.0", "1234"));
        assert_eq!((win.rules.max_rewrites, win.rules.fallback.as_str()), (3, "typed"));
        assert_eq!((win.remote.discoverable, win.remote.device_name.as_str()), (false, "newer"));
        // A key that was emptied is given up.
        win.discard(live.clone());
        win.api.api_key.clear();
        drop(win);
        assert_eq!(SettingsWindow::new(live).api.api_key, "newer");
    }

    /// The saved headers were in another order each time they were read, so they
    /// counted as set since, and what had been typed was gone.
    #[test]
    fn typed_headers_are_there_again() {
        let saved: HashMap<String, String> = ["A", "B", "C", "D", "E", "F"].into_iter().map(|k| (k.to_string(), "1".to_string())).collect();
        let mut cfg = opened();
        let openai = cfg.providers.get_mut("openai").unwrap();
        (openai.extra_headers, openai.extra_query) = (Some(saved.clone()), Some(saved));
        let mut win = SettingsWindow::new(cfg.clone());
        let form = win.providers.get_mut("openai").unwrap();
        form.headers = form.headers.replacen("\"1\"", "\"typed\"", 1);
        let typed = form.headers.clone();
        drop(win);
        let mut win = SettingsWindow::new(cfg.clone());
        assert_eq!((win.providers["openai"].headers.as_str(), win.unsaved()), (typed.as_str(), vec![Tab::Providers]));
        // Also beside a field that is half written.
        win.providers.get_mut("openai").unwrap().query = "{ \"api".into();
        drop(win);
        let win = SettingsWindow::new(cfg.clone());
        assert_eq!((win.providers["openai"].headers.as_str(), win.providers["openai"].query.as_str()), (typed.as_str(), "{ \"api"));
        drop(win);
        // Those that were really set since count.
        cfg.providers.get_mut("openai").unwrap().extra_headers = Some(HashMap::from([("A".to_string(), "newer".to_string())]));
        let mut win = SettingsWindow::new(cfg.clone());
        assert_eq!((win.providers["openai"].headers.as_str(), win.providers["openai"].query.as_str()), ("{\n  \"A\": \"newer\"\n}", "{ \"api"));
        win.discard(cfg);
    }

    /// One frame of `draw` with `events`: what it says, from the top.
    fn drawn(ctx: &egui::Context, events: Vec<egui::Event>, draw: impl FnMut(&mut egui::Ui)) -> Vec<String> {
        placed(ctx, events, draw).into_iter().map(|(_, text)| text).collect()
    }

    /// [`drawn`], with the middle of each text.
    fn placed(ctx: &egui::Context, events: Vec<egui::Event>, draw: impl FnMut(&mut egui::Ui)) -> Vec<(egui::Pos2, String)> {
        fn words(shape: &egui::Shape, out: &mut Vec<(egui::Pos2, String)>) {
            match shape {
                egui::Shape::Vec(all) => all.iter().for_each(|s| words(s, out)),
                egui::Shape::Text(t) => out.push((t.pos + t.galley.rect.center().to_vec2(), t.galley.text().to_string())),
                _ => {}
            }
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 1400.0));
        let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let mut frame = ctx.run_ui(input, draw);
        frame.textures_delta.clear();
        let mut said = Vec::new();
        frame.shapes.iter().for_each(|s| words(&s.shape, &mut said));
        said.sort_by(|a, b| a.0.y.total_cmp(&b.0.y));
        said
    }

    /// One frame of a provider's form with `events`.
    fn form(ctx: &egui::Context, name: &str, edit: &mut ProviderEdit, events: Vec<egui::Event>) -> Vec<String> {
        drawn(ctx, events, |ui| SettingsWindow::provider_form(ui, &Tr::EN, name, edit))
    }

    fn a_window() -> egui::Context {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        crate::style::install(&ctx);
        ctx
    }

    /// Where only the owner knows the address, a key alone makes nothing ready
    /// (it went to OpenAI until 0.7.2), and the form asks for the address first.
    #[test]
    fn a_key_waits_for_an_address() {
        let ctx = a_window();
        let mut win = SettingsWindow::new(Config::default());
        let key = || ProviderEdit { key: "typed".into(), ..Default::default() };
        let row = |said: &[String], label: &str| said.iter().position(|s| s == label).unwrap_or_else(|| panic!("{label}: {said:?}"));
        for name in ["my_gateway", "custom", "azure_openai", "vllm"] {
            win.providers.insert(name.into(), key());
            assert!(!win.provider_is_ready(find_provider_spec(name), name) && !win.configured_providers().contains(name), "{name}");
            win.providers.insert(name.into(), ProviderEdit { base: "https://gw.example/v1".into(), ..key() });
            assert!(win.provider_is_ready(find_provider_spec(name), name) && win.configured_providers().contains(name), "{name}");
            let said = form(&ctx, name, &mut ProviderEdit::default(), Vec::new());
            assert!(row(&said, Tr::EN.api_base) < row(&said, Tr::EN.api_key), "{name}: {said:?}");
            assert!(said.iter().any(|s| s == Tr::EN.api_base_needed) && !said.iter().any(|s| s == Tr::EN.api_base_hint), "{name}: {said:?}");
        }
        // The others are ready with a key, as ever.
        for name in ["openai", "deepseek", "openrouter", "bedrock"] {
            win.providers.insert(name.into(), key());
            assert!(win.provider_is_ready(find_provider_spec(name), name) && win.configured_providers().contains(name), "{name}");
        }
        let said = form(&ctx, "openai", &mut key(), Vec::new());
        assert!(row(&said, Tr::EN.api_key) < row(&said, Tr::EN.api_base), "{said:?}");
        assert!(ProviderEdit::default().settled() && !ProviderEdit::default().is_ready("openai"));
    }

    /// Until 0.7.2 the very address the empty field shows had to be typed.
    #[test]
    fn a_server_on_this_pc_needs_only_a_model() {
        let cfg = Config::default();
        let (state, rt) = puni(&cfg);
        let mut win = SettingsWindow::new(cfg);
        // (OpenVINO has no key in the environment that could make it ready.)
        let spec = find_provider_spec("ovms").unwrap();
        assert!(!win.provider_is_ready(Some(spec), "ovms"), "nobody has touched it");
        win.add_model("ovms", "llama3");
        assert!(win.provider_is_ready(Some(spec), "ovms") && win.stray_models(&win.effective_cfg()).is_empty());
        win.save(&rt, &state, &Lang::En).unwrap();
        let now = live(&rt, &state);
        assert!(punibot_core::config::provider_ready(&now, "ovms") && !now.providers.contains_key("ovms"));
        assert_eq!(punibot_core::config::resolve_model_runtime(&now, None).api_base, spec.default_api_base);
        // Opened again it is still there, and its neighbours are not.
        let win = SettingsWindow::new(now);
        assert!(win.provider_is_ready(Some(spec), "ovms") && !win.provider_is_ready(find_provider_spec("vllm"), "vllm"));
        for t in [&Tr::VI, &Tr::EN] {
            assert!(t.local_first.contains("{name}") && t.local_first.contains("{url}"));
        }
    }

    /// "https://gate.co" on the way to "https://gate.com" is somebody else's.
    #[test]
    fn an_address_counts_when_it_is_written() {
        let ctx = a_window();
        let tab = || vec![egui::Event::Key { key: egui::Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() }];
        let mut edit = ProviderEdit::default();
        form(&ctx, "my_gateway", &mut edit, Vec::new());
        form(&ctx, "my_gateway", &mut edit, tab());
        form(&ctx, "my_gateway", &mut edit, vec![egui::Event::Text("https://gate.co".into())]);
        assert_eq!(edit.base, "https://gate.co");
        // However long the owner stops there.
        edit.changed = None;
        form(&ctx, "my_gateway", &mut edit, Vec::new());
        assert!(edit.is_ready("my_gateway") && !edit.settled());
        // On to the key: the address is done, and the key is after a moment.
        form(&ctx, "my_gateway", &mut edit, tab());
        assert!(edit.settled());
        form(&ctx, "my_gateway", &mut edit, vec![egui::Event::Paste("typed".into())]);
        assert!(edit.key == "typed" && edit.changed.is_some());
        edit.changed = Some(Instant::now());
        assert!(!edit.settled());
        // A pasted address is whole.
        let (ctx, mut edit) = (a_window(), ProviderEdit::default());
        form(&ctx, "my_gateway", &mut edit, Vec::new());
        form(&ctx, "my_gateway", &mut edit, tab());
        form(&ctx, "my_gateway", &mut edit, vec![egui::Event::Paste("https://gate.com/v1".into())]);
        edit.changed = None;
        assert!(edit.base == "https://gate.com/v1" && edit.settled());
    }

    /// The field for the working folder of new chats is not PUNI's own folder.
    #[test]
    fn another_working_folder_leaves_punis_own_folder_alone() {
        let own = opened().agents.defaults.workspace;
        let next = saved(|mine, _| mine.agents.defaults.project_folder = "C:/dự án".into(), |_| {});
        assert_eq!((next.agents.defaults.project_folder.as_str(), next.agents.defaults.workspace), ("C:/dự án", own));
    }
}
