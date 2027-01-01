//! Settings → Channels: per-channel settings from the manifests, status,
//! credential check, and pairing requests.
//!
//! Saving a channel (its own button, or the Save of the window for all of them)
//! writes `channels.<name>` to the live config and restarts only that channel.

use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextFormat};
use punibot_core::channels::settings::{self as chs, ChannelManifest};
use punibot_core::channels::{self, ChannelState, ChannelStatus};
use punibot_core::config::{save_config, Config};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Tr;
use crate::platform;
use crate::style;

/// Form state of one channel: field path → text (bools as "true"/"false").
#[derive(Default)]
struct Form {
    values: HashMap<String, String>,
    enabled: bool,
    /// The settings it was filled from, and what they put into it: what differs
    /// from that was typed here.
    from: Map<String, Value>,
    filled: HashMap<String, String>,
    /// The channel's name for people.
    title: String,
}

fn is_on(sec: &Map<String, Value>) -> bool {
    sec.get("enabled").and_then(Value::as_bool).unwrap_or(false)
}

fn texts_of(sec: &Map<String, Value>, m: &ChannelManifest) -> HashMap<String, String> {
    m.fields.iter().map(|f| (f.field.clone(), chs::field_text(sec, f))).collect()
}

impl Form {
    fn is_typed(&self, field: &str) -> bool {
        self.values.get(field).map_or("", String::as_str) != self.filled.get(field).map_or("", String::as_str)
    }

    fn typed(&self) -> bool {
        self.enabled != is_on(&self.from) || self.values.keys().any(|k| self.is_typed(k))
    }

    /// `sec` with what was typed here, and what is wrong with that.
    fn section(&self, m: &ChannelManifest, mut sec: Map<String, Value>) -> (Map<String, Value>, Option<String>) {
        let mut wrong = None;
        for f in m.fields.iter().filter(|f| self.is_typed(&f.field)) {
            match chs::parse_field(&f.kind, self.values.get(&f.field).map_or("", String::as_str)) {
                Ok(v) => chs::set_field(&mut sec, &f.field, v),
                Err(e) => wrong = Some(format!("{}: {e}", f.field)),
            }
        }
        sec.insert("enabled".into(), json!(self.enabled));
        (sec, wrong)
    }
}

thread_local! {
    /// The forms that held something unsaved when the page was left (the window
    /// closes with a click on any chat). They stand there again when it opens.
    static LEFT: RefCell<HashMap<String, Form>> = RefCell::new(HashMap::new());
}

impl Drop for ChannelsPage {
    fn drop(&mut self) {
        // (Also when there is nothing: what an older page left would come back
        // over what was saved on this one.)
        let typed: HashMap<String, Form> = self.forms.drain().filter(|(_, f)| f.typed()).collect();
        let _ = LEFT.try_with(|l| *l.borrow_mut() = typed);
    }
}

#[derive(Default)]
pub struct ChannelsPage {
    forms: HashMap<String, Form>,
    statuses: HashMap<String, ChannelStatus>,
    statuses_at: Option<Instant>,
    pairing: Value,
    approved: Vec<(String, String)>,
    /// The last code was approved after it had expired: what to say about that.
    expired: Option<String>,
    /// channel → result line of the last check/save (written by tasks).
    notes: Arc<Mutex<HashMap<String, String>>>,
    /// channel → text typed for a sign-in code prompt.
    codes: HashMap<String, String>,
}

/// Draw `data` as a QR code (dark modules on a light quiet zone, so phones
/// can read it in dark mode too).
fn qr_code(ui: &mut egui::Ui, data: &str) {
    let Ok(code) = qrcode::QrCode::new(data.as_bytes()) else {
        ui.label(data);
        return;
    };
    let n = code.width();
    let colors = code.to_colors();
    let quiet = 4;
    let cell = (220.0 / (n + 2 * quiet) as f32).floor().max(2.0);
    let side = cell * (n + 2 * quiet) as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, Color32::WHITE);
    for y in 0..n {
        for x in 0..n {
            if colors[y * n + x] == qrcode::Color::Dark {
                let min = rect.min + egui::vec2((x + quiet) as f32 * cell, (y + quiet) as f32 * cell);
                painter.rect_filled(egui::Rect::from_min_size(min, egui::vec2(cell, cell)), 0.0, Color32::BLACK);
            }
        }
    }
}

/// The current step of a channel's interactive sign-in.
fn login_view(ui: &mut egui::Ui, t: &Tr, state: &Arc<AppState>, name: &str, step: &channels::LoginStep, code: &mut String, p: &style::Palette) {
    use channels::LoginStep;
    egui::Frame::new()
        .fill(p.secondary)
        .stroke(egui::Stroke::new(1.0, p.border))
        .corner_radius(8)
        .inner_margin(12)
        .show(ui, |ui| {
        match step {
            LoginStep::Working(msg) => {
                ui.horizontal(|ui| {
                    crate::style::spinner(ui, 14.0);
                    ui.label(msg);
                });
            }
            LoginStep::Qr { data, hint } => {
                ui.label(hint);
                qr_code(ui, data);
            }
            LoginStep::OpenUrl { url, hint } => {
                ui.label(hint);
                if ui.button(t.ch_open_link).clicked() {
                    platform::open_url(url);
                }
                ui.add(egui::Label::new(RichText::new(url).small().weak()).selectable(true));
            }
            LoginStep::AskCode(prompt) => {
                ui.label(prompt);
                ui.horizontal(|ui| {
                    let resp = ui.add(crate::style::line_edit(code).desired_width(crate::style::fit(ui, 200.0)));
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button(t.ch_submit).clicked() || enter) && !code.trim().is_empty() {
                        state.channels.login_answer(name, code);
                        code.clear();
                    }
                });
            }
            LoginStep::Done(msg) => {
                ui.label(RichText::new(msg).color(p.ok));
            }
            LoginStep::Failed(msg) => {
                ui.add(egui::Label::new(RichText::new(msg).color(p.danger)).selectable(true));
            }
        }
        let finished = matches!(step, LoginStep::Done(_) | LoginStep::Failed(_));
        if ui.button(if finished { t.close } else { t.cancel }).clicked() {
            state.channels.login_cancel(name);
        }
    });
}

fn state_color(p: &style::Palette, s: ChannelState) -> Color32 {
    match s {
        ChannelState::Running => p.ok,
        ChannelState::Starting => p.warn,
        ChannelState::Failed | ChannelState::Unsupported => p.danger,
        ChannelState::Stopped => p.muted_fg,
    }
}

fn state_text<'a>(t: &'a Tr, s: ChannelState) -> &'a str {
    match s {
        ChannelState::Running => t.ch_running,
        ChannelState::Starting => t.ch_starting,
        ChannelState::Failed => t.ch_failed,
        ChannelState::Stopped => t.ch_stopped,
        ChannelState::Unsupported => t.ch_unsupported,
    }
}

/// Said when a pairing request is approved after its code has expired.
pub fn expired_text(t: &Tr, request: &Value) -> String {
    let field = |k: &str| request[k].as_str().unwrap_or("");
    t.pairing_expired.replace("{code}", field("code")).replace("{sender}", field("sender_id")).replace("{channel}", field("channel"))
}

fn section(cfg: &Config, name: &str) -> Map<String, Value> {
    cfg.channels.get(name).and_then(Value::as_object).cloned().unwrap_or_default()
}

impl ChannelsPage {
    fn refresh(&mut self, state: &Arc<AppState>, names: &[String]) {
        if self.statuses_at.is_some_and(|t| t.elapsed() < Duration::from_millis(800)) {
            return;
        }
        for n in names {
            if let Some(s) = state.channels.try_status(n) {
                self.statuses.insert(n.clone(), s);
            }
        }
        self.pairing = punibot_core::pairing::list_payload();
        self.approved = punibot_core::pairing::approved_list();
        self.statuses_at = Some(Instant::now());
    }

    fn form_for(&mut self, cfg: &Config, m: &ChannelManifest) -> &mut Form {
        self.forms.entry(m.name.clone()).or_insert_with(|| {
            let sec = section(cfg, &m.name);
            let values = texts_of(&sec, m);
            Form { filled: values.clone(), values, enabled: is_on(&sec), from: sec, title: m.display_name.clone() }
        })
    }

    /// The page with what was typed and not saved when it was left, but not over
    /// what was set since, and without what was emptied (a token): "Close" gives
    /// that up, and the next Save of something else would carry it out.
    pub fn open(cfg: &Config) -> Self {
        let mut page = Self::default();
        page.forms = LEFT.try_with(|l| std::mem::take(&mut *l.borrow_mut())).unwrap_or_default();
        page.go_by(cfg, false);
        for Form { values, filled, .. } in page.forms.values_mut() {
            for (field, text) in values.iter_mut().filter(|(_, text)| text.trim().is_empty()) {
                if let Some(was) = filled.get(field) {
                    text.clone_from(was);
                }
            }
        }
        page
    }

    /// The channels whose form holds something that is not saved.
    pub fn unsaved(&self) -> Vec<String> {
        let mut out: Vec<String> = self.forms.values().filter(|f| f.typed()).map(|f| f.title.clone()).collect();
        out.sort();
        out
    }

    /// Forgets what was typed and not saved.
    pub fn discard(&mut self) {
        self.forms.clear();
    }

    /// Types `text` into a field, as the tests of the window do (`enabled` is the switch).
    #[cfg(test)]
    pub fn type_into(&mut self, cfg: &Config, channel: &str, field: &str, text: &str) {
        let form = self.form_for(cfg, &chs::manifest(channel).expect("a channel"));
        if field == "enabled" {
            form.enabled = text == "true";
        } else {
            form.values.insert(field.into(), text.into());
        }
    }

    /// `cfg` was changed elsewhere (an import, another page): the forms show it,
    /// with what was typed here.
    pub fn follow(&mut self, cfg: &Config) {
        self.go_by(cfg, true);
    }

    /// `typed_stays`: as in [`Self::renew`].
    fn go_by(&mut self, cfg: &Config, typed_stays: bool) {
        let names: Vec<String> = self.forms.keys().cloned().collect();
        for m in names.iter().filter_map(|n| chs::manifest(n)) {
            self.renew(&m, section(cfg, &m.name), typed_stays);
        }
    }

    /// Saves every form that holds something unsaved, as its own button does.
    /// Returns what could not be saved, and why.
    pub fn save_all(&mut self, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) -> Vec<String> {
        let mut names: Vec<String> = self.forms.iter().filter(|(_, f)| f.typed()).map(|(n, _)| n.clone()).collect();
        names.sort();
        let mut left = Vec::new();
        for m in names.iter().filter_map(|n| chs::manifest(n)) {
            if let Err(why) = self.save_form(t, rt, state, cfg, &m) {
                left.push(format!("{}: {why}", m.display_name));
            }
        }
        left
    }

    /// Saves one channel's form and has the channel go by it. `Err`: why not.
    fn save_form(&mut self, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, m: &ChannelManifest) -> Result<(), String> {
        let Some(form) = self.forms.get(&m.name) else { return Ok(()) };
        let (sec, wrong) = form.section(m, section(cfg, &m.name));
        let missing = chs::missing_requirements(m, &sec);
        let why = wrong.or_else(|| (form.enabled && !missing.is_empty()).then(|| t.ch_missing.replace("{x}", &missing.join(", "))));
        let saved = match why {
            Some(why) => Err(why),
            None => rt.block_on(async {
                let mut live = state.config.write().await;
                let mut next = live.clone();
                next.channels.insert(m.name.clone(), Value::Object(sec));
                save_config(&next).map_err(|e| e.to_string())?;
                *live = next.clone();
                Ok::<_, String>(next)
            }),
        };
        let note = saved.as_ref().map_or_else(|e| format!("{}: {e}", t.error), |_| t.saved.to_string());
        self.notes.lock().unwrap().insert(m.name.clone(), note);
        let live = saved?;
        cfg.channels = live.channels.clone();
        // From now on it is filled from what was saved.
        self.forms.remove(&m.name);
        self.statuses_at = None;
        let (st, n) = (state.clone(), m.name.clone());
        rt.spawn(async move { st.channels.sync_channel(&st, &live, &n).await });
        Ok(())
    }

    /// The settings of a channel are `live` now: its form shows what is new in
    /// them, over a field that was typed into as well unless `typed_stays`.
    fn renew(&mut self, m: &ChannelManifest, live: Map<String, Value>, typed_stays: bool) {
        // (Not what `cfg` says: another save may have taken them in already.)
        let Some(form) = self.forms.get_mut(&m.name).filter(|f| f.from != live) else { return };
        let filled = texts_of(&live, m);
        for (field, now) in &filled {
            if form.filled.get(field) != Some(now) && !(typed_stays && form.is_typed(field)) {
                form.values.insert(field.clone(), now.clone());
            }
        }
        let before = is_on(&form.from);
        if is_on(&live) != before && !(typed_stays && form.enabled != before) {
            form.enabled = is_on(&live);
        }
        (form.filled, form.from) = (filled, live);
    }

    /// A sign-in has stored the keys it was given (`live`): they go into the open
    /// form too, or "Save and apply" would write its empty fields over them. What
    /// the user has typed into the other fields stays.
    fn take_signed_in(&mut self, cfg: &mut Config, m: &ChannelManifest, live: Map<String, Value>) {
        self.renew(m, live.clone(), false);
        if section(cfg, &m.name) != live {
            cfg.channels.insert(m.name.clone(), Value::Object(live));
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        let supported: Vec<String> = channels::supported_channels().into_iter().map(str::to_string).collect();
        let manifests: Vec<ChannelManifest> = chs::all_channel_manifests().into_iter().filter(|m| supported.contains(&m.name)).collect();
        self.refresh(state, &supported);
        let starting = self.statuses.values().any(|s| s.state == ChannelState::Starting);
        let repaint = if starting { Duration::from_millis(800) } else { Duration::from_secs(4) };
        ui.ctx().request_repaint_after(repaint);
        let p = style::palette(ui);

        style::section(ui, t.channels_options, None, Some(t.channels_help), |_| {}, |ui| self.global_flags(ui, t, rt, state, cfg));
        self.pairing_section(ui, t, state);
        ui.add_space(8.0);
        for m in &manifests {
            self.channel_row(ui, t, rt, state, cfg, m, p);
        }
        if manifests.is_empty() {
            style::empty_state(ui, crate::icons::Icon::MESSAGE, t.ch_unsupported);
        }
    }

    fn global_flags(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        let mut changed = false;
        let mut progress = cfg.channels.get("sendProgress").and_then(Value::as_bool).unwrap_or(true);
        let mut hints = cfg.channels.get("sendToolHints").and_then(Value::as_bool).unwrap_or(true);
        changed |= crate::style::toggle_row(ui, &mut progress, t.send_progress).changed();
        changed |= crate::style::toggle_row(ui, &mut hints, t.send_tool_hints).changed();
        if changed {
            let res = rt.block_on(async {
                let mut c = state.config.write().await;
                c.channels.insert("sendProgress".into(), json!(progress));
                c.channels.insert("sendToolHints".into(), json!(hints));
                save_config(&c).map(|_| c.channels.clone()).map_err(|e| e.to_string())
            });
            if let Ok(ch) = res {
                cfg.channels = ch;
            }
        }
    }

    fn pairing_section(&mut self, ui: &mut egui::Ui, t: &Tr, state: &Arc<AppState>) {
        let requests = self.pairing.get("requests").and_then(Value::as_array).cloned().unwrap_or_default();
        let title = if requests.is_empty() { t.pairing.to_string() } else { format!("{} ({})", t.pairing, requests.len()) };
        crate::style::card(ui, |ui| crate::style::collapsing(RichText::new(title).family(crate::style::sb())).id_salt("pairing").default_open(!requests.is_empty()).show(ui, |ui| {
            ui.label(RichText::new(t.pairing_help).small().weak());
            if let Some(text) = &self.expired {
                let warn = style::palette(ui).warn;
                ui.label(RichText::new(text).color(warn));
            }
            if requests.is_empty() {
                ui.label(RichText::new(t.no_pending).weak());
            }
            let mut changed = false;
            for r in &requests {
                let code = r.get("code").and_then(Value::as_str).unwrap_or("");
                let ch = r.get("channel").and_then(Value::as_str).unwrap_or("");
                let who = r.get("sender_id").and_then(Value::as_str).unwrap_or("");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(code).monospace().strong());
                    ui.label(format!("{ch} · {who}"));
                    if ui.button(t.approve).clicked() {
                        self.expired = punibot_core::pairing::approve_code(code).err().map(|_| expired_text(t, r));
                        changed = true;
                    }
                    if ui.button(t.deny).clicked() {
                        let _ = punibot_core::pairing::deny_code(code);
                        self.expired = None;
                        changed = true;
                    }
                });
            }
            if !self.approved.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(t.approved).small().family(crate::style::sb()));
                for (ch, id) in self.approved.clone() {
                    ui.horizontal(|ui| {
                        ui.label(format!("{ch} · {id}"));
                        if ui.button(t.revoke).clicked() {
                            punibot_core::pairing::revoke(&ch, &id);
                            changed = true;
                        }
                    });
                }
            }
            if changed {
                self.statuses_at = None;
                let _ = state.events.send(punibot_core::events::BusEvent { chat_id: None, payload: json!({ "event": "pairing_changed" }) });
            }
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn channel_row(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config, m: &ChannelManifest, p: &style::Palette) {
        let status = self.statuses.get(&m.name).cloned().unwrap_or_default();
        let mut job = LayoutJob::default();
        let fmt = |c: Color32| TextFormat { color: c, font_id: FontId::proportional(14.0), ..Default::default() };
        job.append(&m.display_name, 0.0, fmt(p.fg));
        // The state in words, coloured by itself: no dot in front of the name.
        let small = |c: Color32| TextFormat { color: c, font_id: FontId::proportional(12.5), valign: egui::Align::Center, ..Default::default() };
        job.append(&format!("   {}", state_text(t, status.state)), 0.0, small(state_color(p, status.state)));
        if let Some(d) = status.detail.as_ref().filter(|_| status.state == ChannelState::Running) {
            job.append(&format!(" · {d}"), 0.0, small(p.muted_fg));
        }

        let name = m.name.clone();
        if matches!(state.channels.login_step(&name), Some(channels::LoginStep::Done(_))) {
            if let Ok(live) = state.config.try_read() {
                self.take_signed_in(cfg, m, section(&live, &name));
            }
        }
        let notes = self.notes.clone();
        let mut save = false;
        let mut code_input = std::mem::take(self.codes.entry(name.clone()).or_default());
        crate::style::card(ui, |ui| crate::style::collapsing(job).id_salt(("channel", &name)).show(ui, |ui| {
            if let Some(err) = status.error.as_ref().filter(|_| matches!(status.state, ChannelState::Failed | ChannelState::Starting | ChannelState::Unsupported)) {
                ui.add(egui::Label::new(RichText::new(err).small().color(p.danger)).selectable(true));
            }
            let form = self.form_for(cfg, m);
            crate::style::check(ui, &mut form.enabled, t.enable);
            ui.add_space(4.0);
            egui::Grid::new(("ch-grid", &name)).num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                for f in &m.fields {
                    let v = form.values.entry(f.field.clone()).or_default();
                    ui.label(RichText::new(crate::style::humanize_key(&f.field)).size(13.0).color(p.muted_fg)).on_hover_text(&f.key);
                    match f.kind.as_str() {
                        "bool" => {
                            let mut on = if v.is_empty() { f.default_text() == "true" } else { v == "true" };
                            if crate::style::check(ui, &mut on, "").changed() {
                                *v = on.to_string();
                            }
                        }
                        "enum" => {
                            let shown = if v.is_empty() { format!("({})", f.default_text()) } else { v.clone() };
                            crate::style::combo(("ch-enum", &name, &f.field)).selected_text(shown).show_ui(ui, |ui| {
                                crate::style::menu_value(ui, v, String::new(), format!("({})", f.default_text()));
                                for c in &f.choices {
                                    crate::style::menu_value(ui, v, c.clone(), c);
                                }
                            });
                        }
                        "json" => {
                            ui.add(egui::TextEdit::multiline(v).code_editor().desired_rows(2).desired_width(crate::style::fit(ui, 320.0)).hint_text(f.default_text()));
                        }
                        kind => {
                            ui.add(crate::style::line_edit(v).password(kind == "secret").desired_width(crate::style::fit(ui, 320.0)).hint_text(f.default_text()));
                        }
                    }
                    ui.end_row();
                }
            });
            // Values the form would save.
            let (sec, parse_error) = form.section(m, section(cfg, &name));
            let sec_for_login = sec.clone();
            let missing = chs::missing_requirements(m, &sec);
            if !missing.is_empty() {
                ui.label(RichText::new(t.ch_missing.replace("{x}", &missing.join(", "))).small().color(p.warn));
            }
            if let Some(e) = &parse_error {
                ui.label(RichText::new(e).small().color(p.danger));
            }
            ui.horizontal(|ui| {
                let can_save = parse_error.is_none() && (missing.is_empty() || !form.enabled);
                if ui.add_enabled(can_save, egui::Button::new(RichText::new(t.save_apply).family(crate::style::sb()).color(p.primary_fg)).fill(p.primary).stroke(egui::Stroke::NONE).corner_radius(8)).clicked() {
                    save = true;
                }
                if ui.add_enabled(parse_error.is_none() && missing.is_empty(), egui::Button::new(t.check)).clicked() {
                    notes.lock().unwrap().insert(name.clone(), t.checking.to_string());
                    let (st, n, nt, ctx) = (state.clone(), name.clone(), notes.clone(), ui.ctx().clone());
                    let (ok, failed) = (t.check_ok.to_string(), t.error.to_string());
                    rt.spawn(async move {
                        let line = match chs::verify(&st, &n, sec).await {
                            Ok(d) => format!("{ok}: {d}"),
                            Err(e) => format!("{failed}: {e}"),
                        };
                        nt.lock().unwrap().insert(n, line);
                        ctx.request_repaint();
                    });
                }
                if channels::driver(&name).is_some_and(|f| f.supports_login()) && ui.button(t.ch_sign_in).clicked() {
                    let st = state.clone();
                    let (n, sec2) = (name.clone(), sec_for_login.clone());
                    if let Err(e) = rt.block_on(async move { st.channels.start_login(&st, &n, sec2) }) {
                        notes.lock().unwrap().insert(name.clone(), format!("{}: {e}", t.error));
                    }
                }
                if !m.official_url.is_empty() && ui.link(t.docs).clicked() {
                    platform::open_url(&m.official_url);
                }
            });
            if let Some(n) = notes.lock().unwrap().get(&name) {
                ui.add(egui::Label::new(RichText::new(n).small()).selectable(true));
            }
            if let Some(step) = state.channels.login_step(&name) {
                login_view(ui, t, state, &name, &step, &mut code_input, p);
            }
            ui.add_space(4.0);
        }));
        self.codes.insert(name.clone(), code_input);
        if save {
            // (A failure stands in the channel's note.)
            let _ = self.save_form(t, rt, state, cfg, m);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scanning the code of Feishu, QQ or WeChat stores keys while the form is
    /// open: saving the form keeps them.
    #[test]
    fn saving_the_form_after_a_sign_in_keeps_the_keys() {
        punibot_channels::register_all();
        let m = chs::all_channel_manifests().into_iter().find(|m| m.name == "feishu").expect("feishu");
        let field = |name: &str| m.fields.iter().find(|f| f.field == name).unwrap_or_else(|| panic!("{name}: {:?}", m.fields.iter().map(|f| &f.field).collect::<Vec<_>>()));
        let (id, secret) = (field("appId"), field("appSecret"));
        let other = m.fields.iter().find(|f| f.kind == "text" && f.field != "appId" || f.kind == "string" && f.field != "appId").unwrap_or(secret);
        let mut cfg = Config::default();
        let mut page = ChannelsPage::default();
        page.form_for(&cfg, &m).values.insert("typed".into(), "mine".into());
        let mut live = Map::new();
        live.insert("appId".into(), json!("cli_1"));
        live.insert("appSecret".into(), json!("s3cret"));
        live.insert("hidden".into(), json!(true));
        // Another section was saved meanwhile, and `cfg` knows them already.
        cfg.channels.insert("feishu".into(), Value::Object(live.clone()));
        page.take_signed_in(&mut cfg, &m, live.clone());
        let form = page.form_for(&cfg, &m);
        assert_eq!((form.values[&id.field].as_str(), form.values[&secret.field].as_str(), form.values["typed"].as_str()), ("cli_1", "s3cret", "mine"));
        assert_eq!(section(&cfg, "feishu"), live);
        // Once only: what is typed from now on is not taken away again.
        page.form_for(&cfg, &m).values.insert(other.field.clone(), "typed later".into());
        page.take_signed_in(&mut cfg, &m, live);
        assert_eq!(page.form_for(&cfg, &m).values[&other.field], "typed later");
    }

    /// The page closes with a click on any chat: what was typed is there again.
    #[test]
    fn what_was_typed_is_there_again() {
        let m = chs::manifest("telegram").expect("telegram");
        let mut cfg = Config::default();
        let mut page = ChannelsPage::open(&cfg);
        page.form_for(&cfg, &m);
        assert!(page.unsaved().is_empty(), "opened is not typed");
        page.form_for(&cfg, &m).values.insert("token".into(), "bot-typed".into());
        assert_eq!(page.unsaved(), ["Telegram"]);
        drop(page);
        // Its settings have changed meanwhile, on the phone or by an import.
        cfg.channels.insert("telegram".into(), json!({ "enabled": true, "proxy": "http://127.0.0.1:1" }));
        let mut page = ChannelsPage::open(&cfg);
        let form = page.form_for(&cfg, &m);
        assert_eq!((form.values["token"].as_str(), form.enabled), ("bot-typed", true));
        // Only what was typed is laid over them.
        let (sec, wrong) = form.section(&m, section(&cfg, "telegram"));
        assert_eq!((Value::Object(sec), wrong), (json!({ "enabled": true, "token": "bot-typed", "proxy": "http://127.0.0.1:1" }), None));
        // Left once more, and then the token was set otherwise: that is newer.
        drop(page);
        cfg.channels.insert("telegram".into(), json!({ "enabled": true, "token": "bot-newer" }));
        let mut page = ChannelsPage::open(&cfg);
        assert_eq!(page.form_for(&cfg, &m).values["token"], "bot-newer");
        assert!(page.unsaved().is_empty());
        // A token that was emptied is given up with the page, a switch is not.
        page.type_into(&cfg, "telegram", "token", "");
        page.type_into(&cfg, "telegram", "enabled", "false");
        drop(page);
        let mut page = ChannelsPage::open(&cfg);
        let form = page.form_for(&cfg, &m);
        assert_eq!((form.values["token"].as_str(), form.enabled), ("bot-newer", false));
        page.discard();
        drop(page);
        assert!(ChannelsPage::open(&cfg).unsaved().is_empty(), "once, and not after it was given up");
    }

    /// What config.json holds beside the fields of the form (an older version, or
    /// nanobot, wrote it) stays when the form is saved.
    #[test]
    fn a_setting_that_is_not_offered_stays() {
        let m = chs::manifest("telegram").expect("telegram");
        assert!(m.fields.iter().all(|f| f.field != "richMessages"));
        let mut cfg = Config::default();
        cfg.channels.insert("telegram".into(), json!({ "enabled": true, "token": "a", "richMessages": true }));
        let mut page = ChannelsPage::default();
        page.type_into(&cfg, "telegram", "token", "b");
        let (sec, wrong) = page.form_for(&cfg, &m).section(&m, section(&cfg, "telegram"));
        assert_eq!((Value::Object(sec), wrong), (json!({ "enabled": true, "token": "b", "richMessages": true }), None));
        page.discard();
    }

    /// Two pages for a moment, and the older one goes last: what it leaves counts
    /// only until the newer one is closed.
    #[test]
    fn an_older_page_brings_nothing_back() {
        let cfg = Config::default();
        let (mut older, newer) = (ChannelsPage::open(&cfg), ChannelsPage::open(&cfg));
        older.type_into(&cfg, "telegram", "token", "bot-wrong");
        drop(older);
        drop(newer);
        assert!(ChannelsPage::open(&cfg).unsaved().is_empty());
    }
}
