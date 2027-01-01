//! Settings → MCP (servers, presets, custom servers, import, sign-in) and
//! Settings → Plugins (Agent Plugins in `<workspace>/plugins`).
//!
//! Changes here are saved and applied at once (like the old WebUI). What stands
//! in a form whose own button was not pressed goes with the window's Save button
//! ([`McpPage::save_all`]).

use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextFormat};
use punibot_core::config::{deep_merge, save_config, Config};
use punibot_core::mcp::{self, McpPresetDef, ServerStatus, ServerView, SignIn};
use punibot_core::plugins::{self, AgentPlugin};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Tr;
use crate::platform;
use crate::settings::{both_changes, SettingsTr};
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

impl CustomForm {
    fn typed(&self) -> bool {
        [&self.name, &self.command, &self.args, &self.env, &self.url, &self.headers].iter().any(|v| !v.trim().is_empty())
    }

    /// Enough of it is there to add the server.
    fn whole(&self) -> bool {
        !self.name.trim().is_empty() && !if self.kind == 0 { &self.command } else { &self.url }.trim().is_empty()
    }

    fn server(&self) -> Value {
        let mut srv = json!({ "type": KINDS[self.kind].0, "toolTimeout": 30 });
        if self.kind == 0 {
            srv["command"] = json!(self.command.trim());
            srv["args"] = json!(lines(&self.args).collect::<Vec<_>>());
            let env: serde_json::Map<String, Value> = lines(&self.env).filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_string(), json!(v.trim()))).collect();
            if !env.is_empty() {
                srv["env"] = Value::Object(env);
            }
        } else {
            srv["url"] = json!(self.url.trim());
            let headers: serde_json::Map<String, Value> = lines(&self.headers).filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), json!(v.trim()))).collect();
            if !headers.is_empty() {
                srv["headers"] = Value::Object(headers);
            }
        }
        srv
    }
}

/// Something that is edited: as it was filled in, and as it stands there now.
struct Typed<T> {
    filled: T,
    now: T,
}

impl<T: Clone + PartialEq> Typed<T> {
    fn new(v: T) -> Self {
        Self { filled: v.clone(), now: v }
    }

    fn changed(&self) -> bool {
        self.now != self.filled
    }
}

/// The fields of a server under "Advanced", those of its preset among them.
#[derive(Clone, PartialEq)]
struct Fields {
    timeout: u64,
    tools: String,
    use_proxy: bool,
    preset: HashMap<String, String>,
}

impl Fields {
    fn of(srv: &Value, preset: Option<&McpPresetDef>) -> Self {
        Self {
            timeout: mcp::tool_timeout(srv),
            tools: mcp::enabled_tools(srv).join(", "),
            use_proxy: srv.get("useProxy").and_then(Value::as_bool).unwrap_or(false),
            preset: preset.into_iter().flat_map(|p| &p.fields).map(|f| (f.name.clone(), mcp::extract_field_value(srv, f).unwrap_or_default())).collect(),
        }
    }

    /// What stands in this field of the preset; `None` when it is empty.
    fn value(&self, name: &str) -> Option<&str> {
        self.preset.get(name).map(|s| s.trim()).filter(|s| !s.is_empty())
    }

    /// `srv` with those of these fields that are another than they were `filled`
    /// in: the others are not the owner's word, and may be old by now.
    fn over(&self, filled: &Fields, mut srv: Value, preset: Option<&McpPresetDef>) -> Value {
        for f in preset.into_iter().flat_map(|p| &p.fields).filter(|f| self.preset.get(&f.name) != filled.preset.get(&f.name)) {
            match self.value(&f.name) {
                Some(v) => mcp::apply_field_to_server(&mut srv, f, v),
                None => mcp::clear_field_of_server(&mut srv, f),
            }
        }
        let tools: Vec<String> = self.tools.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let remote = mcp::transport_of(&srv) != mcp::Transport::Stdio;
        if let Some(obj) = srv.as_object_mut() {
            if self.timeout != filled.timeout {
                obj.remove("tool_timeout");
                obj.insert("toolTimeout".into(), json!(self.timeout));
            }
            if self.tools != filled.tools {
                obj.remove("enabled_tools");
                obj.insert("enabledTools".into(), json!(if tools.is_empty() { vec!["*".to_string()] } else { tools }));
            }
            if remote && self.use_proxy != filled.use_proxy {
                obj.insert("useProxy".into(), json!(self.use_proxy));
            }
        }
        srv
    }
}

/// The two forms of one server.
struct ServerEdit {
    fields: Typed<Fields>,
    json: Typed<String>,
}

impl ServerEdit {
    fn new(srv: &Value, preset: Option<&McpPresetDef>) -> Self {
        Self { fields: Typed::new(Fields::of(srv, preset)), json: Typed::new(text_of(srv)) }
    }

    fn changed(&self) -> bool {
        self.fields.changed() || self.json.changed()
    }

    /// The server is `srv` now. What was typed stays, but not where that is new:
    /// it was chosen later, in the other form, by the switch or on another page.
    fn follow(&mut self, srv: &Value, preset: Option<&McpPresetDef>) {
        let live = Fields::of(srv, preset);
        let Typed { filled, now } = &mut self.fields;
        if live.timeout != filled.timeout {
            now.timeout = live.timeout;
        }
        if live.tools != filled.tools {
            now.tools.clone_from(&live.tools);
        }
        if live.use_proxy != filled.use_proxy {
            now.use_proxy = live.use_proxy;
        }
        for (name, v) in live.preset.iter().filter(|(name, v)| filled.preset.get(*name) != Some(*v)) {
            now.preset.insert(name.clone(), v.clone());
        }
        *filled = live;

        let text = text_of(srv);
        if !self.json.changed() {
            self.json = Typed::new(text);
        } else if text != self.json.filled {
            // (What is half written stays as it is, and is joined when it is saved.)
            if let (Ok(filled), Ok(typed)) = (server_from(&self.json.filled), server_from(&self.json.now)) {
                let now = both_changes(Some(&filled), Some(srv), Some(&typed)).unwrap_or(typed);
                self.json = Typed { filled: text, now: text_of(&now) };
            }
        }
    }

    /// The page opens again, and the server is `srv` by now: [`Self::follow`], and
    /// what was only taken out or emptied stands there as before. "Close" gives
    /// that up, and the next Save of something else would carry it out.
    fn come_back(&mut self, srv: &Value, preset: Option<&McpPresetDef>) {
        self.follow(srv, preset);
        let Typed { filled, now } = &mut self.fields;
        if now.tools.trim().is_empty() {
            now.tools.clone_from(&filled.tools);
        }
        for (name, v) in now.preset.iter_mut().filter(|(_, v)| v.trim().is_empty()) {
            v.clone_from(filled.preset.get(name).unwrap_or(&String::new()));
        }
        // (JSON with anything new in it stays as it was typed: a server written
        // anew, or a key under another name, must not come back mixed with the old.)
        if let Ok(typed) = server_from(&self.json.now) {
            let mut whole = srv.clone();
            deep_merge(&mut whole, typed);
            if whole == *srv {
                self.json.now = text_of(srv);
            }
        }
    }
}

fn preset_of<'a>(presets: &'a [McpPresetDef], server: &str) -> Option<&'a McpPresetDef> {
    presets.iter().find(|p| p.name == server)
}

fn text_of(srv: &Value) -> String {
    serde_json::to_string_pretty(srv).unwrap_or_default()
}

/// The server written as JSON in its form.
fn server_from(text: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err("JSON object expected".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// What was typed and not saved when the page was left (the window closes with a
/// click on any chat). It stands there again when it opens.
struct Left {
    edits: HashMap<String, ServerEdit>,
    picked: Option<String>,
    values: HashMap<String, String>,
    custom: CustomForm,
    import: String,
}

thread_local! {
    static LEFT: RefCell<Option<Left>> = const { RefCell::new(None) };
}

impl Drop for McpPage {
    fn drop(&mut self) {
        self.edits.retain(|_, e| e.changed());
        // (Also when there is nothing: what an older page left would come back
        // over what was saved on this one.)
        let left = (!self.unsaved("").is_empty()).then(|| Left {
            edits: std::mem::take(&mut self.edits),
            picked: self.picked.take(),
            values: std::mem::take(&mut self.values),
            custom: std::mem::take(&mut self.custom),
            import: std::mem::take(&mut self.import),
        });
        let _ = LEFT.try_with(|l| *l.borrow_mut() = left);
    }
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
    /// The page over the `servers` there are, with what was typed and not saved
    /// when it was left.
    pub fn open(servers: &BTreeMap<String, Value>) -> Self {
        let mut page = Self::default();
        if let Some(l) = LEFT.try_with(|l| l.borrow_mut().take()).ok().flatten() {
            page.edits = l.edits;
            page.picked = l.picked;
            page.values = l.values;
            page.custom = l.custom;
            page.import = l.import;
        }
        for (name, edit) in &mut page.edits {
            if let Some(srv) = servers.get(name) {
                edit.come_back(srv, preset_of(&page.presets, name));
            }
        }
        page.follow(servers);
        page
    }

    /// The settings have these `servers` now.
    pub fn follow(&mut self, servers: &BTreeMap<String, Value>) {
        self.edits.retain(|name, _| servers.contains_key(name));
        for (name, edit) in &mut self.edits {
            if let Some(srv) = servers.get(name) {
                edit.follow(srv, preset_of(&self.presets, name));
            }
        }
    }

    /// Forgets what was typed and not saved.
    pub fn discard(&mut self) {
        self.edits.clear();
        self.picked = None;
        self.values.clear();
        self.custom = CustomForm::default();
        self.import.clear();
    }

    /// Types `json` into the form of a server, and `command` into that of a new
    /// one, as the tests of the window do.
    #[cfg(test)]
    pub fn type_into(&mut self, srv: &Value, name: &str, json: &str, command: &str) {
        let mut edit = ServerEdit::new(srv, None);
        edit.json.now = json.into();
        self.edits.insert(name.into(), edit);
        self.custom.command = command.into();
    }

    /// The preset whose fields are being filled in.
    fn picked_preset(&self) -> Option<&McpPresetDef> {
        let name = self.picked.as_deref().filter(|_| self.values.values().any(|v| !v.trim().is_empty()))?;
        self.presets.iter().find(|p| p.name == name)
    }

    /// The servers whose forms hold something that is not saved; `new` is what one
    /// without a name is called.
    pub fn unsaved(&self, new: &str) -> Vec<String> {
        let mut out: Vec<String> = self.edits.iter().filter(|(_, e)| e.changed()).map(|(n, _)| n.clone()).collect();
        out.sort();
        out.extend(self.picked_preset().map(|p| p.display_name.clone()));
        if self.custom.typed() {
            let name = self.custom.name.trim();
            out.push(if name.is_empty() { new.to_string() } else { name.to_string() });
        }
        if !self.import.trim().is_empty() {
            out.push("JSON".into());
        }
        out
    }

    /// Saves and applies what stands in the forms, as their own buttons do.
    /// Returns what could not be saved, and why. (What stands in the forms for new
    /// servers replaces none that is there: only the button of the import does.)
    pub fn save_all(&mut self, t: &Tr, st: &SettingsTr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) -> Vec<String> {
        let mut left = Vec::new();
        let mut names: Vec<String> = self.edits.iter().filter(|(_, e)| e.changed()).map(|(n, _)| n.clone()).collect();
        names.sort();
        for name in names {
            if let Err(why) = self.save_forms(t, rt, state, cfg, &name, true, true) {
                left.push(format!("{name}: {why}"));
            }
        }
        if let Some(preset) = self.picked_preset().cloned() {
            let missing: Vec<&str> = preset.fields.iter().filter(|f| f.required && self.values.get(&f.name).is_none_or(|v| v.trim().is_empty())).map(|f| f.label.as_str()).collect();
            let done = if !missing.is_empty() {
                Err(t.ch_missing.replace("{x}", &missing.join(", ")))
            } else if cfg.tools.mcp_servers.contains_key(&preset.name) {
                Err(t.name_taken.to_string())
            } else {
                self.put_server(rt, state, cfg, &preset.name, mcp::preset_server(&preset, &self.values))
            };
            match done {
                Ok(()) => {
                    self.picked = None;
                    self.values.clear();
                }
                Err(why) => left.push(format!("{}: {why}", preset.display_name)),
            }
        }
        if self.custom.typed() {
            let name = self.custom.name.trim().to_string();
            let done = if cfg.tools.mcp_servers.contains_key(&name) {
                Err(t.name_taken.to_string())
            } else if self.custom.whole() {
                self.put_server(rt, state, cfg, &name, self.custom.server())
            } else {
                Err(st.server_not_whole.to_string())
            };
            match done {
                Ok(()) => self.custom = CustomForm::default(),
                Err(why) => left.push(format!("{}: {why}", if name.is_empty() { st.server_new } else { name.as_str() })),
            }
        }
        if !self.import.trim().is_empty() {
            let done = mcp::parse_import(&self.import).and_then(|found| {
                let taken: Vec<&str> = found.iter().filter(|(name, srv)| cfg.tools.mcp_servers.get(*name).is_some_and(|there| there != *srv)).map(|(name, _)| name.as_str()).collect();
                if !taken.is_empty() {
                    return Err(format!("{}: {}", taken.join(", "), t.name_taken));
                }
                if self.update_servers(rt, state, cfg, |m| m.extend(found)) { Ok(()) } else { Err(self.said()) }
            });
            match done {
                Ok(()) => self.import.clear(),
                Err(why) => left.push(format!("JSON: {why}")),
            }
        }
        left
    }

    /// Saves what was typed in the two forms of a server (or in one of them), and
    /// nothing else that stands in them: it goes over the server as it is now.
    #[allow(clippy::too_many_arguments)]
    fn save_forms(&mut self, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, name: &str, fields: bool, json: bool) -> Result<(), String> {
        let preset = preset_of(&self.presets, name).cloned();
        let Some(edit) = self.edits.get_mut(name) else { return Ok(()) };
        // (One that was empty before is not what the owner has just done.)
        let Typed { filled, now } = &edit.fields;
        let emptied = |name: &str| now.value(name).is_none() && filled.value(name).is_some();
        let missing: Vec<&str> = preset.iter().flat_map(|p| &p.fields).filter(|f| f.required && emptied(&f.name)).map(|f| f.label.as_str()).collect();
        if fields && !missing.is_empty() {
            return Err(t.ch_missing.replace("{x}", &missing.join(", ")));
        }
        let whole = |edit: &ServerEdit| Ok::<_, String>((server_from(&edit.json.filled)?, server_from(&edit.json.now)?));
        let typed = if json { Some(whole(edit)?) } else { None };
        let form = fields.then(|| (edit.fields.filled.clone(), edit.fields.now.clone()));
        if let (Some((filled, now)), false) = (&form, json) {
            // What is being written in the JSON gets them, too. (A key among the
            // arguments is no key of the JSON: with one more argument typed there
            // only one of the two would stay.)
            if let Ok((was, typed)) = whole(edit) {
                edit.json.filled = text_of(&now.over(filled, was, preset.as_ref()));
                edit.json.now = text_of(&now.over(filled, typed, preset.as_ref()));
            }
        }
        let done = self.update_servers(rt, state, cfg, |m| {
            let Some(there) = m.get_mut(name) else { return };
            if let Some((filled, now)) = &typed {
                *there = both_changes(Some(filled), Some(now), Some(&*there)).unwrap_or_else(|| now.clone());
            }
            if let Some((filled, now)) = &form {
                *there = now.over(filled, there.clone(), preset.as_ref());
            }
        });
        if !done {
            return Err(self.said());
        }
        if let (Some(srv), Some(edit)) = (cfg.tools.mcp_servers.get(name), self.edits.get_mut(name)) {
            let fresh = ServerEdit::new(srv, preset.as_ref());
            if fields {
                edit.fields = fresh.fields;
            }
            if json {
                edit.json = fresh.json;
            }
        }
        Ok(())
    }

    fn put_server(&mut self, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, name: &str, srv: Value) -> Result<(), String> {
        let done = self.update_servers(rt, state, cfg, |m| {
            m.insert(name.to_string(), srv);
        });
        if done { Ok(()) } else { Err(self.said()) }
    }

    /// The result line of the last action.
    fn said(&self) -> String {
        self.msg.lock().unwrap().clone().unwrap_or_default()
    }

    fn set_msg(&self, m: impl Into<String>) {
        *self.msg.lock().unwrap() = Some(m.into());
    }

    fn refresh(&mut self, state: &Arc<AppState>) {
        if self.view_at.is_none_or(|t| t.elapsed() > Duration::from_millis(700)) {
            // Never block the UI thread; keep the last view if the list is busy.
            if let Some(v) = state.mcp.try_snapshot() {
                // A plugin whose files have changed has just been refused: its
                // switch is off once the list is read again.
                if v.iter().any(|s| s.changed && !self.view.iter().any(|old| old.name == s.name && old.changed)) {
                    self.plugins = None;
                }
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
                self.follow(&cfg.tools.mcp_servers);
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
                    if v.signed_in && ui.button(t.sign_out).clicked() {
                        let mcp = state.mcp.clone();
                        let n = name.to_string();
                        rt.spawn(async move { mcp.sign_out(&n).await });
                        self.view_at = None;
                    }
                    // (The server may refuse a sign-in that is still there.)
                    let wanted = !v.signed_in || v.status == ServerStatus::AuthorizationRequired;
                    if wanted && ui.button(RichText::new(t.sign_in).family(crate::style::sb())).clicked() {
                        let mcp = state.mcp.clone();
                        let n = name.to_string();
                        let ctx = ui.ctx().clone();
                        rt.spawn(async move {
                            let _ = mcp.sign_in(&n, platform::open_url).await;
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
        let preset = preset_of(&self.presets, name).cloned();
        let edit = self.edits.entry(name.to_string()).or_insert_with(|| ServerEdit::new(srv, preset.as_ref()));
        let remote = mcp::transport_of(srv) != mcp::Transport::Stdio;
        let mut apply = false;
        crate::style::collapsing(t.advanced).id_salt(("mcp-set", name)).show(ui, |ui| {
            egui::Grid::new(("mcp-grid", name)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for f in preset.iter().flat_map(|p| p.fields.iter()) {
                    ui.label(&f.label);
                    let v = edit.fields.now.preset.entry(f.name.clone()).or_default();
                    ui.add(crate::style::line_edit(v).password(f.secret).hint_text(&f.placeholder).desired_width(crate::style::fit(ui, 300.0)));
                    ui.end_row();
                }
                ui.label(t.tool_timeout);
                ui.add(egui::DragValue::new(&mut edit.fields.now.timeout).range(1..=3600));
                ui.end_row();
                ui.label(t.enabled_tools);
                ui.add(crate::style::line_edit(&mut edit.fields.now.tools).hint_text("*").desired_width(crate::style::fit(ui, 300.0)));
                ui.end_row();
                if remote {
                    ui.label("");
                    crate::style::check(ui, &mut edit.fields.now.use_proxy, t.use_proxy);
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
            ui.add(egui::TextEdit::multiline(&mut edit.json.now).code_editor().desired_rows(6).desired_width(f32::INFINITY));
            if ui.button(t.apply).clicked() {
                apply_json = true;
            }
        });
        // (What was typed in the other of the two forms stays there.)
        if apply || apply_json {
            match self.save_forms(t, rt, state, cfg, name, apply, apply_json) {
                Ok(()) => self.set_msg(t.saved),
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
                    platform::open_url(&preset.docs_url);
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
        let ready = !taken && f.whole();
        if taken {
            ui.label(RichText::new(t.name_taken).small().weak());
        }
        if ui.add_enabled(ready, egui::Button::new(t.add)).clicked() {
            let srv = f.server();
            if self.put_server(rt, state, cfg, &name, srv).is_ok() {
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
                    platform::open_url(&plugin.repository);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A form shows what the settings say, and keeps what was typed; the page
    /// closes with a click on any chat, and it is there again.
    #[test]
    fn what_was_typed_stays_until_it_is_saved() {
        let srv = json!({ "command": "npx", "toolTimeout": 30 });
        let mut edit = ServerEdit::new(&srv, None);
        edit.fields.now.tools = "read, write".into();
        // Its button "Disable" was pressed meanwhile.
        let off = json!({ "command": "npx", "toolTimeout": 30, "disabled": true });
        edit.follow(&off, None);
        assert!(edit.fields.changed() && !edit.json.changed() && edit.json.now.contains("disabled"));
        assert_eq!(edit.fields.now.over(&edit.fields.filled, off.clone(), None), json!({ "command": "npx", "toolTimeout": 30, "disabled": true, "enabledTools": ["read", "write"] }));

        let servers = BTreeMap::from([("fs".to_string(), off)]);
        let mut page = McpPage::open(&servers);
        assert!(page.unsaved("new").is_empty());
        page.edits.insert("fs".into(), edit);
        page.custom.command = "node".into();
        page.import = "{".into();
        assert_eq!(page.unsaved("new"), ["fs", "new", "JSON"]);
        drop(page);
        let mut page = McpPage::open(&servers);
        assert_eq!((page.unsaved("new").len(), page.edits["fs"].fields.now.tools.as_str()), (3, "read, write"));
        page.discard();
        drop(page);
        assert!(McpPage::open(&servers).unsaved("new").is_empty(), "once, and not after it was given up");
        assert!(server_from("[1]").is_err() && server_from("{").is_err());
    }

    /// PUNI with one server, switched off so that nothing is started, and the
    /// page over it.
    fn page_over(name: &str, srv: Value) -> (Arc<AppState>, Runtime, Config, McpPage) {
        let mut cfg = Config::default();
        cfg.tools.mcp_servers.insert(name.into(), srv.clone());
        let state = AppState::new(cfg.clone(), punibot_core::db::DbStore::open(std::path::Path::new(":memory:")).unwrap());
        let mut page = McpPage::open(&cfg.tools.mcp_servers);
        page.edits.insert(name.into(), ServerEdit::new(&srv, preset_of(&page.presets, name)));
        (state.clone(), Runtime::of(state), cfg, page)
    }

    /// A key is applied under "Advanced" while the JSON of the same server is
    /// being written: the Save behind it wrote the old key back.
    #[test]
    fn one_form_takes_nothing_from_the_other() {
        // (In the environment, and among the arguments: there it is no key of the JSON.)
        for (name, token) in [("fs", None), ("context7", Some("context7_api_key"))] {
            let srv = json!({ "command": "npx", "args": ["-y", "--api-key", "OLD"], "env": { "A": "1" }, "disabled": true });
            let (state, rt, mut cfg, mut page) = page_over(name, srv);
            let written = |cfg: &Config| cfg.tools.mcp_servers[name].clone();
            let edit = page.edits.get_mut(name).unwrap();
            edit.json.now = edit.json.now.replace("\"-y\"", "\"-y\", \"--verbose\"").replace("\"1\"", "\"2\"");
            edit.fields.now.timeout = 300;
            if let Some(field) = token {
                assert_eq!(edit.fields.now.preset[field], "OLD");
                edit.fields.now.preset.insert(field.into(), "NEW".into());
            }
            page.save_forms(&Tr::EN, &rt, &state, &mut cfg, name, true, false).unwrap();
            let key = if token.is_some() { "NEW" } else { "OLD" };
            let now = json!({ "command": "npx", "args": ["-y", "--api-key", key], "env": { "A": "1" }, "disabled": true, "toolTimeout": 300 });
            assert_eq!(written(&cfg), now, "{name}: only what was typed there");
            // What is still open shows it as well, and is saved with it.
            assert_eq!(page.unsaved("new"), [name]);
            assert!(page.edits[name].json.now.contains(key) && page.edits[name].json.now.contains("300"), "{}", page.edits[name].json.now);
            assert!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg).is_empty() && page.unsaved("new").is_empty());
            let now = json!({ "command": "npx", "args": ["-y", "--verbose", "--api-key", key], "env": { "A": "2" }, "disabled": true, "toolTimeout": 300 });
            assert_eq!(written(&cfg), now, "{name}");
            assert_eq!(rt.block_on(async { state.config.read().await.tools.mcp_servers[name].clone() }), now);
        }
    }

    /// The key of a ready-made server is emptied under "Advanced": until 0.7.2 the
    /// page said "Saved", and the old key was there again.
    #[test]
    fn an_emptied_field_takes_its_value_away() {
        let token = "hugging_face_token";
        let srv = json!({ "url": "https://huggingface.co/mcp", "headers": { "Authorization": "Bearer hf_old", "X-Team": "1" }, "disabled": true });
        let (state, rt, mut cfg, mut page) = page_over("hugging-face", srv);
        let edit = page.edits.get_mut("hugging-face").unwrap();
        assert_eq!(edit.fields.now.preset[token], "hf_old");
        edit.fields.now.preset.insert(token.into(), " ".into());
        // (What is being written in the JSON must not bring it back.)
        edit.json.now = edit.json.now.replace("\"X-Team\": \"1\"", "\"X-Team\": \"2\"");
        page.save_forms(&Tr::EN, &rt, &state, &mut cfg, "hugging-face", true, false).unwrap();
        assert_eq!(cfg.tools.mcp_servers["hugging-face"], json!({ "url": "https://huggingface.co/mcp", "headers": { "X-Team": "1" }, "disabled": true }));
        assert_eq!(page.edits["hugging-face"].fields.now.preset[token], "");
        assert!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg).is_empty() && page.unsaved("new").is_empty());
        let now = json!({ "url": "https://huggingface.co/mcp", "headers": { "X-Team": "2" }, "disabled": true });
        assert_eq!(rt.block_on(async { state.config.read().await.tools.mcp_servers["hugging-face"].clone() }), now);

        // What the server cannot do without is asked for by its name, and nothing is
        // saved. A field that was empty all along keeps nobody from saving.
        let srv = json!({ "command": "uvx", "env": { "CLICKHOUSE_HOST": "db", "CLICKHOUSE_PORT": "9000" }, "disabled": true });
        let (state, rt, mut cfg, mut page) = page_over("clickhouse", srv.clone());
        let typed = |page: &mut McpPage, host: &str| {
            let now = &mut page.edits.get_mut("clickhouse").unwrap().fields.now;
            now.preset.insert("clickhouse_host".into(), host.into());
            now.preset.insert("clickhouse_port".into(), String::new());
        };
        typed(&mut page, "");
        assert_eq!(page.save_forms(&Tr::EN, &rt, &state, &mut cfg, "clickhouse", true, false).unwrap_err(), "Missing: ClickHouse host");
        assert_eq!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg), ["clickhouse: Missing: ClickHouse host"]);
        assert_eq!((&cfg.tools.mcp_servers["clickhouse"], page.unsaved("new")), (&srv, vec!["clickhouse".to_string()]));
        typed(&mut page, "db2");
        page.save_forms(&Tr::EN, &rt, &state, &mut cfg, "clickhouse", true, false).unwrap();
        assert_eq!(cfg.tools.mcp_servers["clickhouse"], json!({ "command": "uvx", "env": { "CLICKHOUSE_HOST": "db2" }, "disabled": true }));
    }

    /// The switch, and the other way round: JSON applied with tools typed above it.
    #[test]
    fn what_was_chosen_later_stays() {
        let srv = json!({ "command": "npx", "enabledTools": ["read"] });
        let off = json!({ "command": "npx", "enabledTools": ["read"], "disabled": true });
        let mut edit = ServerEdit::new(&srv, None);
        edit.json.now = text_of(&json!({ "command": "npx", "enabledTools": ["read"], "args": ["x"] }));
        edit.follow(&off, None);
        assert_eq!(server_from(&edit.json.now).unwrap(), json!({ "command": "npx", "enabledTools": ["read"], "args": ["x"], "disabled": true }));

        let (state, rt, mut cfg, mut page) = page_over("fs", off);
        let edit = page.edits.get_mut("fs").unwrap();
        edit.fields.now.tools = "read, write".into();
        edit.json.now = text_of(&json!({ "command": "npx", "enabledTools": ["read"], "disabled": true, "toolTimeout": 300 }));
        page.save_forms(&Tr::EN, &rt, &state, &mut cfg, "fs", false, true).unwrap();
        assert_eq!((page.edits["fs"].fields.now.timeout, page.unsaved("new")), (300, vec!["fs".to_string()]));
        assert!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg).is_empty());
        let now = json!({ "command": "npx", "enabledTools": ["read", "write"], "disabled": true, "toolTimeout": 300 });
        assert_eq!(cfg.tools.mcp_servers["fs"], now);

        // Half written it waits, and takes nothing back when it is whole.
        let edit = page.edits.get_mut("fs").unwrap();
        let whole = edit.json.now.replace("npx", "bunx");
        edit.json.now = whole[..whole.len() - 1].into();
        assert_eq!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg).len(), 1);
        page.update_servers(&rt, &state, &mut cfg, |m| m.get_mut("fs").unwrap()["toolTimeout"] = json!(60));
        page.edits.get_mut("fs").unwrap().json.now = whole;
        assert!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg).is_empty());
        assert_eq!((&cfg.tools.mcp_servers["fs"]["command"], &cfg.tools.mcp_servers["fs"]["toolTimeout"]), (&json!("bunx"), &json!(60)));

        // JSON that was pasted and not imported replaces no server with the big
        // Save; a new one comes in.
        page.import = r#"{ "fs": { "command": "old", "disabled": true } }"#.into();
        let said = page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg);
        assert!(said.len() == 1 && said[0].contains("fs: That name") && cfg.tools.mcp_servers["fs"]["command"] == "bunx", "{said:?}");
        page.import = r#"{ "two": { "command": "npx", "disabled": true } }"#.into();
        assert!(page.save_all(&Tr::EN, &SettingsTr::EN, &rt, &state, &mut cfg).is_empty() && cfg.tools.mcp_servers.len() == 2);
    }

    /// "Edit JSON" stood open while the server was switched off, or on: its button
    /// "Apply" put the server back as it had been.
    #[test]
    fn json_from_before_the_switch_does_not_turn_it_back() {
        // (Nobody listens there.)
        let on = json!({ "url": "http://127.0.0.1:9/mcp" });
        let off = json!({ "url": "http://127.0.0.1:9/mcp", "disabled": true });
        for (before, after) in [(&on, &off), (&off, &on)] {
            for typed in [false, true] {
                let (state, rt, mut cfg, mut page) = page_over("fs", before.clone());
                let mut want = after.clone();
                if typed {
                    let edit = page.edits.get_mut("fs").unwrap();
                    edit.json.now = edit.json.now.replace("/mcp", "/other");
                    want["url"] = json!("http://127.0.0.1:9/other");
                }
                page.update_servers(&rt, &state, &mut cfg, |m| m.extend([("fs".to_string(), after.clone())]));
                page.save_forms(&Tr::EN, &rt, &state, &mut cfg, "fs", false, true).unwrap();
                assert_eq!((&cfg.tools.mcp_servers["fs"], server_from(&page.edits["fs"].json.now).as_ref()), (&want, Ok(&want)), "{typed}");
            }
        }
    }

    /// The page was closed with something unsaved in it, and opens later.
    #[test]
    fn what_comes_back_is_older_than_what_was_set_since() {
        let srv = json!({ "command": "npx", "env": { "TOKEN": "first", "B": "1" }, "disabled": true });
        let servers = |srv: Value| BTreeMap::from([("fs".to_string(), srv)]);
        let left = |json: Value, tools: &str, now: Value| {
            let mut page = McpPage::open(&servers(srv.clone()));
            let mut edit = ServerEdit::new(&srv, None);
            edit.json.now = text_of(&json);
            edit.fields.now.tools = tools.into();
            page.edits.insert("fs".into(), edit);
            drop(page);
            let mut page = McpPage::open(&servers(now));
            let edit = page.edits.remove("fs").expect("it is still there");
            (server_from(&edit.json.now).unwrap(), edit.fields.now.tools)
        };
        let typed = json!({ "command": "npx", "env": { "TOKEN": "typed", "B": "2" }, "disabled": true });
        assert_eq!(left(typed.clone(), "read", srv.clone()), (typed.clone(), "read".into()));
        // The token was set otherwise since; the rest is still what was typed.
        let since = json!({ "command": "npx", "env": { "TOKEN": "newer", "B": "1" }, "disabled": true, "enabledTools": ["x"] });
        let both = json!({ "command": "npx", "env": { "TOKEN": "newer", "B": "2" }, "disabled": true, "enabledTools": ["x"] });
        assert_eq!(left(typed, "read", since), (both, "x".into()));
        // What was taken out or emptied is given up with "Close".
        assert_eq!(left(json!({ "command": "npx" }), " ", srv.clone()), (srv.clone(), "*".into()));
        // A server written anew, or a key under another name, is nothing of the old one.
        for typed in [json!({ "url": "https://mcp.example.com/mcp" }), json!({ "command": "npx", "env": { "API_TOKEN": "first", "B": "1" } })] {
            assert_eq!(left(typed.clone(), "*", srv.clone()), (typed, "*".into()));
        }
        // A server that is gone has no form.
        let mut page = McpPage::open(&servers(srv.clone()));
        page.type_into(&srv, "fs", "{", "");
        drop(page);
        assert!(McpPage::open(&BTreeMap::new()).unsaved("new").is_empty());
    }
}
