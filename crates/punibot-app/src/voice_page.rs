//! Settings → Voice: the voice provider (Free AIDO / Edge or ElevenLabs with
//! a web session imported from `eleven_tts.py` or an API key), the voice and
//! model, and how PUNI talks: spoken answers, the microphone, the mascot's lines.

use eframe::egui::{self, RichText};
use punibot_core::config::{Config, TtsConfig};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use punibot_core::tts;
use std::sync::{Arc, Mutex};

use crate::i18n::Tr;
use crate::icons::Icon;
use crate::talk::WakeProblem;
use crate::wake::{Lesson, LESSON};

/// Models offered in the drop-down (any other id can still be typed into config.json).
const MODELS: &[&str] = &["eleven_v4", "eleven_v3", "eleven_flash_v2_5", "eleven_turbo_v2_5", "eleven_multilingual_v2"];

#[derive(Default)]
pub struct VoicePage {
    voices: Arc<Mutex<Option<Result<Vec<tts::Voice>, String>>>>,
    loading_voices: Arc<Mutex<bool>>,
    usage: Arc<Mutex<Option<Vec<(tts::SessionInfo, Result<tts::Usage, String>)>>>>,
    free_status: Arc<Mutex<Option<tts::FreeStatus>>>,
    checking_free: Arc<Mutex<bool>>,
    free_checked: bool,
    message: Option<String>,
    paste: String,
    api_key: Option<String>,
    /// A line to say with the form's settings (the app plays it).
    pub test: Option<(String, TtsConfig)>,
    /// How "Hey PUNI" is doing (the app fills it in every frame).
    pub wake: WakeView,
    pub wake_action: Option<WakeAction>,
    /// What came of the last lesson.
    lesson: Option<Lesson>,
}

#[derive(Default)]
pub struct WakeView {
    pub problem: Option<WakeProblem>,
    pub listening: bool,
    /// Calls still to hear in the running lesson.
    pub lesson: usize,
    pub learned: Option<Lesson>,
    /// Calls it knows.
    pub taught: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeAction {
    Lesson,
    CancelLesson,
    Forget,
}

impl VoicePage {
    fn load_voices(&self, rt: &Runtime, state: &Arc<AppState>, cfg: TtsConfig, ctx: &egui::Context) {
        let mut loading = self.loading_voices.lock().unwrap();
        if *loading {
            return;
        }
        *loading = true;
        let (voices, flag, st, ctx) = (self.voices.clone(), self.loading_voices.clone(), state.clone(), ctx.clone());
        rt.spawn(async move {
            let r = tts::list_voices(&st.http, &cfg).await;
            *voices.lock().unwrap() = Some(r);
            *flag.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }

    fn check_free_status(&mut self, rt: &Runtime, state: &Arc<AppState>, cfg: TtsConfig, ctx: &egui::Context) {
        let mut checking = self.checking_free.lock().unwrap();
        if *checking {
            return;
        }
        *checking = true;
        self.free_checked = true;
        let (slot, flag, st, ctx) = (self.free_status.clone(), self.checking_free.clone(), state.clone(), ctx.clone());
        rt.spawn(async move {
            let status = tts::free_status(&st.http, &cfg).await;
            *slot.lock().unwrap() = Some(status);
            *flag.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }

    /// "Hey PUNI": on or off, how sure it has to be, and teaching it a voice.
    fn wake_section(&mut self, ui: &mut egui::Ui, t: &Tr, c: &mut TtsConfig) {
        if let Some(l) = self.wake.learned.take() {
            self.lesson = Some(l);
        }
        crate::style::section(ui, t.wake_title, None, Some(t.wake_help), |_| {}, |ui| {
            let p = *crate::style::palette(ui);
            crate::style::toggle_row(ui, &mut c.wake, t.wake_enabled);
            if !c.wake {
                return;
            }
            let (dot, text) = match &self.wake.problem {
                Some(WakeProblem::NoRecognizer) => (p.danger, t.wake_no_recognizer.to_string()),
                Some(WakeProblem::NoTranscription) => (p.warn, t.wake_no_transcription.to_string()),
                Some(WakeProblem::Waiting) => (p.warn, t.voice_mic_waits.to_string()),
                Some(WakeProblem::Failed(e)) if crate::talk::mic_refused(e) => (p.danger, t.voice_no_mic.to_string()),
                Some(WakeProblem::Failed(e)) => (p.danger, e.clone()),
                None if self.wake.listening && self.wake.taught > 0 => (p.ok, t.wake_knows_you.to_string()),
                None if self.wake.listening => (p.warn, t.wake_listening.to_string()),
                None => (p.warn, t.wake_starting.to_string()),
            };
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, dot);
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(p.muted_fg)).wrap());
            });
            ui.add_space(4.0);
            crate::style::field_row(ui, t.wake_sensitivity, |ui| {
                let levels = ["strict", "normal", "keen"];
                let sel = levels.iter().position(|m| *m == c.wake_sensitivity).unwrap_or(1);
                if let Some(i) = crate::style::segmented(ui, "wake-sensitivity", &[t.wake_strict, t.wake_normal, t.wake_keen], sel) {
                    c.wake_sensitivity = levels[i].to_string();
                }
            });
            if !self.wake.listening {
                return;
            }
            ui.add_space(8.0);
            ui.add(egui::Label::new(RichText::new(t.wake_teach_help).size(12.5).color(p.muted_fg)).wrap());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if self.wake.lesson > 0 {
                    crate::style::spinner(ui, 14.0);
                    let done = LESSON.saturating_sub(self.wake.lesson);
                    ui.label(RichText::new(t.wake_say_it.replace("{n}", &done.to_string()).replace("{all}", &LESSON.to_string())).size(13.0).color(p.fg));
                    if crate::style::secondary_button(ui, None, t.cancel).clicked() {
                        self.wake_action = Some(WakeAction::CancelLesson);
                    }
                    return;
                }
                let teach = if self.wake.taught == 0 { crate::style::primary_button(ui, Some(Icon::MIC), t.wake_teach) } else { crate::style::secondary_button(ui, Some(Icon::MIC), t.wake_teach_more) };
                if teach.clicked() {
                    self.lesson = None;
                    self.wake_action = Some(WakeAction::Lesson);
                }
                if self.wake.taught > 0 && crate::style::secondary_button(ui, Some(Icon::TRASH), t.wake_forget).clicked() {
                    self.lesson = None;
                    self.wake_action = Some(WakeAction::Forget);
                }
            });
            let note = match &self.lesson {
                Some(Lesson::Learned) => Some((p.ok, t.wake_understood.to_string())),
                Some(Lesson::Unclear) => Some((p.warn, t.wake_unclear.to_string())),
                None => None,
            };
            if let Some((color, text)) = note {
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).wrap());
            }
        });
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        let p = *crate::style::palette(ui);
        if let Some(m) = self.message.clone() {
            ui.horizontal(|ui| {
                crate::icons::show(ui, Icon::INFO, 16.0, p.muted_fg);
                if ui.add(egui::Label::new(RichText::new(&m).size(12.5).color(p.fg)).wrap().sense(egui::Sense::click())).clicked() {
                    self.message = None;
                }
            });
            ui.add_space(8.0);
        }
        let stt_label = if punibot_core::media_ai::transcription_key_set(cfg) {
            cfg.tools.transcription.provider.clone()
        } else if tts::has_stt_credentials(&cfg.tts) {
            t.voice_stt_eleven.to_string()
        } else {
            t.voice_stt_none.to_string()
        };
        let c = &mut cfg.tts;

        self.wake_section(ui, t, c);

        // Provider & account.
        let mut recheck_free = tts::is_free(c) && !self.free_checked;
        let help = if tts::is_free(c) { t.voice_free_help } else { t.voice_account_help };
        crate::style::section(ui, t.voice_provider, None, Some(help), |_| {}, |ui| {
            let providers = ["free", "elevenlabs"];
            let p_sel = if tts::is_free(c) { 0 } else { 1 };
            ui.horizontal(|ui| {
                if let Some(i) = crate::style::segmented(ui, "tts-provider", &[t.voice_provider_free, t.voice_provider_eleven], p_sel) {
                    c.provider = providers[i].to_string();
                    *self.voices.lock().unwrap() = None;
                    *self.usage.lock().unwrap() = None;
                    if i == 0 {
                        recheck_free = true;
                    }
                }
            });
            ui.add_space(6.0);
            if tts::is_free(c) {
                let status = self.free_status.lock().unwrap().as_ref().map(|s| (s.local_server, s.aido_token, s.edge_ready));
                let checking = *self.checking_free.lock().unwrap();
                crate::style::card(ui, |ui| {
                    let (local_dot, local_text) = if status.is_some_and(|s| s.0) {
                        (p.ok, t.voice_free_status_local)
                    } else {
                        (p.muted_fg, t.voice_free_status_local_off)
                    };
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, local_dot);
                        ui.add(egui::Label::new(RichText::new(local_text).size(12.5).color(p.fg)).wrap());
                    });
                    if status.is_some_and(|s| s.1) {
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, p.ok);
                            ui.add(egui::Label::new(RichText::new(t.voice_free_status_token).size(12.5).color(p.fg)).wrap());
                        });
                    }
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, p.ok);
                        ui.add(egui::Label::new(RichText::new(t.voice_free_status_edge).size(12.5).color(p.fg)).wrap());
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if checking {
                            crate::style::spinner(ui, 14.0);
                            ui.label(RichText::new(t.checking).size(12.5).color(p.muted_fg));
                        } else if crate::style::secondary_button(ui, Some(Icon::REFRESH), t.voice_check_status).clicked() {
                            recheck_free = true;
                        }
                    });
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t.voice_free_aido_url).size(13.0).color(p.fg));
                    ui.add(crate::style::line_edit(&mut c.aido_url).hint_text("http://127.0.0.1:8765").desired_width(280.0));
                });
            } else {
                let modes = ["web", "apiKey"];
                let sel = modes.iter().position(|m| *m == c.auth).unwrap_or(0);
                ui.horizontal(|ui| {
                    if let Some(i) = crate::style::segmented(ui, "tts-auth", &[t.voice_auth_web, t.voice_auth_api], sel) {
                        c.auth = modes[i].to_string();
                        *self.voices.lock().unwrap() = None;
                        *self.usage.lock().unwrap() = None;
                    }
                });
                ui.add_space(6.0);
                if c.auth == "apiKey" {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.voice_api_key).size(13.0).color(p.fg));
                        let key = self.api_key.get_or_insert_with(|| c.api_key.clone().unwrap_or_default());
                        if ui.add(crate::style::line_edit(key).password(true).hint_text("sk_…").desired_width(320.0)).changed() {
                            let k = key.trim().to_string();
                            c.api_key = (!k.is_empty()).then_some(k);
                        }
                    });
                } else {
                    // Every stored session (account), with its state and quota.
                    let sessions = tts::web_sessions();
                    let usage = self.usage.lock().unwrap().clone().unwrap_or_default();
                    if sessions.is_empty() {
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, p.warn);
                            ui.add(egui::Label::new(RichText::new(t.voice_no_session).size(13.0).color(p.fg)).wrap());
                        });
                    }
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    let mut remove = None;
                    for s in &sessions {
                        crate::style::card(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (dot, state_text) = if s.expired {
                                    (p.danger, t.voice_session_expired.to_string())
                                } else if s.exhausted_until > now {
                                    let when = chrono::DateTime::from_timestamp(s.exhausted_until as i64, 0)
                                        .map(|d| d.with_timezone(&chrono::Local).format("%d/%m %H:%M").to_string())
                                        .unwrap_or_default();
                                    (p.warn, t.voice_session_spent.replace("{when}", &when))
                                } else {
                                    (p.ok, t.voice_session_ok.to_string())
                                };
                                let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                                ui.painter().circle_filled(r.center(), 4.0, dot);
                                let text_w = (ui.available_width() - 90.0).max(120.0);
                                ui.vertical(|ui| {
                                    ui.set_max_width(text_w);
                                    ui.add(egui::Label::new(crate::style::strong(&s.label, 13.5).color(p.fg)).truncate());
                                    let mut line = state_text;
                                    if let Some((_, Ok(u))) = usage.iter().find(|(i, _)| i.id == s.id) {
                                        line = format!("{line} \u{b7} {}", t.voice_usage.replace("{used}", &u.used.to_string()).replace("{limit}", &u.limit.to_string()).replace("{tier}", &u.tier));
                                    } else if let Some((_, Err(e))) = usage.iter().find(|(i, _)| i.id == s.id) {
                                        line = format!("{line} \u{b7} {e}");
                                    }
                                    ui.add(egui::Label::new(RichText::new(line).size(12.0).color(p.muted_fg)).wrap());
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if crate::style::secondary_button(ui, Some(Icon::TRASH), t.voice_remove).clicked() {
                                        remove = Some(s.id.clone());
                                    }
                                });
                            });
                        });
                    }
                    if let Some(id) = remove {
                        tts::remove_web_session(&id);
                        *self.voices.lock().unwrap() = None;
                    }
                    ui.add(egui::Label::new(RichText::new(t.voice_sessions_help).size(12.0).color(p.muted_fg)).wrap());
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let label = if sessions.is_empty() { t.voice_import } else { t.voice_add_session };
                        if crate::style::secondary_button(ui, Some(Icon::IMPORT), label).clicked() {
                            let pick = rfd::FileDialog::new().add_filter("eleven_tts", &["py", "json"]).set_title("eleven_tts.py").pick_file();
                            if let Some(path) = pick {
                                self.message = Some(match tts::import_web_session(&path) {
                                    Ok(i) => {
                                        *self.voices.lock().unwrap() = None;
                                        t.voice_imported.replace("{source}", &i.source)
                                    }
                                    Err(e) => format!("{}: {e}", t.error),
                                });
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.voice_paste).size(12.5).color(p.muted_fg));
                        ui.add(crate::style::line_edit(&mut self.paste).password(true).hint_text("AMf-\u{2026}").desired_width(240.0));
                        if !self.paste.trim().is_empty() && crate::style::secondary_button(ui, Some(Icon::CHECK), t.voice_paste_save).clicked() {
                            self.message = Some(match tts::set_web_token(&self.paste) {
                                Ok(_) => t.voice_imported.replace("{source}", "token"),
                                Err(e) => format!("{}: {e}", t.error),
                            });
                            self.paste.clear();
                        }
                    });
                }
                ui.add_space(6.0);
                let usage = self.usage.lock().unwrap().clone();
                ui.horizontal(|ui| {
                    if crate::style::secondary_button(ui, Some(Icon::CHART), t.voice_check_usage).clicked() {
                        let (slot, st, tcfg, ctx) = (self.usage.clone(), state.clone(), c.clone(), ui.ctx().clone());
                        rt.spawn(async move {
                            let r = tts::usage_all(&st.http, &tcfg).await;
                            *slot.lock().unwrap() = Some(r);
                            ctx.request_repaint();
                        });
                    }
                    // With an API key the one quota shows here; sessions show theirs above.
                    if c.auth == "apiKey" {
                        match usage.as_ref().and_then(|u| u.first()) {
                            Some((_, Ok(u))) => {
                                let line = t.voice_usage.replace("{used}", &u.used.to_string()).replace("{limit}", &u.limit.to_string()).replace("{tier}", &u.tier);
                                ui.label(RichText::new(line).size(12.5).color(p.muted_fg));
                            }
                            Some((_, Err(e))) => {
                                ui.add(egui::Label::new(RichText::new(e).size(12.5).color(p.danger)).truncate());
                            }
                            None => {}
                        }
                    }
                });
                ui.label(RichText::new(t.voice_parallel.replace("{n}", &tts::max_parallel(c).to_string())).size(12.0).color(p.muted_fg));
                ui.add_space(4.0);
                crate::style::toggle_row(ui, &mut c.fallback_free, t.voice_fallback_free);
            }
        });
        if recheck_free && tts::is_free(c) {
            self.check_free_status(rt, state, c.clone(), ui.ctx());
        }

        // The voice.
        let is_free = tts::is_free(c);
        let loading = *self.loading_voices.lock().unwrap();
        let mut load = false;
        crate::style::section(
            ui,
            t.voice_voice,
            None,
            None,
            |ui| {
                if !is_free {
                    if loading {
                        crate::style::spinner(ui, 14.0);
                    } else if crate::style::secondary_button(ui, Some(Icon::REFRESH), t.voice_load).clicked() {
                        load = true;
                    }
                }
            },
            |ui| {
                if is_free {
                    let list = tts::free_voices();
                    egui::Grid::new("tts-free-voice-grid").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                        ui.label(RichText::new(t.voice_voice).size(13.0).color(p.fg));
                        let current = c.free_voice.clone();
                        let shown = list
                            .iter()
                            .find(|x| x.id == current)
                            .map(|x| x.name.clone())
                            .unwrap_or_else(|| if current.trim().is_empty() { "aido:deepgram:female".to_string() } else { current.clone() });
                        crate::style::combo("tts-free-voice").selected_text(shown).width(340.0).height(360.0).show_ui(ui, |ui| {
                            for v in &list {
                                let label = if v.description.is_empty() { v.name.clone() } else { format!("{}  \u{b7}  {}", v.name, v.description) };
                                if crate::style::menu_item(ui, v.id == current, label).clicked() {
                                    c.free_voice = v.id.clone();
                                }
                            }
                        });
                        ui.end_row();
                        ui.label(RichText::new(t.voice_voice_id).size(13.0).color(p.fg));
                        ui.add(crate::style::line_edit(&mut c.free_voice).hint_text("aido:deepgram:female").desired_width(300.0));
                        ui.end_row();
                    });
                    ui.add_space(4.0);
                    egui::Grid::new("tts-free-sliders").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label(RichText::new(t.voice_free_speed).size(12.5).color(p.muted_fg));
                        crate::style::slider(ui, &mut c.free_speed, 0.5..=2.0, 0.05, Some(2));
                        ui.end_row();
                        ui.label(RichText::new(t.voice_volume).size(12.5).color(p.muted_fg));
                        crate::style::slider(ui, &mut c.volume, 0.0..=1.0, 0.01, Some(2));
                        ui.end_row();
                    });
                } else {
                    let voices = self.voices.lock().unwrap().clone();
                    if let Some(Err(e)) = &voices {
                        ui.add(egui::Label::new(RichText::new(e).size(12.5).color(p.danger)).wrap());
                        ui.add_space(4.0);
                    }
                    egui::Grid::new("tts-voice-grid").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    {
                        ui.label(RichText::new(t.voice_voice).size(13.0).color(p.fg));
                        let current = tts::voice_id(c);
                        let shown = if !c.voice_name.is_empty() && c.voice_id == current {
                            c.voice_name.clone()
                        } else {
                            voices.as_ref().and_then(|v| v.as_ref().ok()).and_then(|v| v.iter().find(|x| x.id == current)).map(|x| x.name.clone()).unwrap_or_else(|| current.clone())
                        };
                        crate::style::combo("tts-voice").selected_text(shown).width(300.0).height(360.0).show_ui(ui, |ui| {
                            if let Some(Ok(list)) = &voices {
                                for v in list {
                                    let label = if v.description.is_empty() { v.name.clone() } else { format!("{}  \u{b7}  {}", v.name, v.description) };
                                    if crate::style::menu_item(ui, v.id == current, label).clicked() {
                                        c.voice_id = v.id.clone();
                                        c.voice_name = v.name.clone();
                                    }
                                }
                            } else {
                                ui.label(RichText::new(t.voice_load).size(12.5).color(p.muted_fg));
                            }
                        });
                    }
                    ui.end_row();
                    {
                        ui.label(RichText::new(t.voice_voice_id).size(13.0).color(p.fg));
                        let hint = t.voice_default.replace("{x}", &tts::voice_id(&TtsConfig { voice_id: String::new(), ..c.clone() }));
                        if ui.add(crate::style::line_edit(&mut c.voice_id).hint_text(hint).desired_width(240.0)).changed() {
                            c.voice_name.clear();
                        }
                    }
                    ui.end_row();

                    {
                        ui.label(RichText::new(t.voice_model).size(13.0).color(p.fg));
                        let default = tts::model_id(&TtsConfig { model_id: String::new(), ..c.clone() });
                        let shown = if c.model_id.trim().is_empty() { t.voice_default.replace("{x}", &default) } else { c.model_id.clone() };
                        crate::style::combo("tts-model").selected_text(shown).width(300.0).show_ui(ui, |ui| {
                            if crate::style::menu_item(ui, c.model_id.trim().is_empty(), t.voice_default.replace("{x}", &default)).clicked() {
                                c.model_id.clear();
                            }
                            for m in MODELS {
                                if crate::style::menu_item(ui, c.model_id == *m, *m).clicked() {
                                    c.model_id = m.to_string();
                                }
                            }
                        });
                    }
                    ui.end_row();
                    });
                    ui.add_space(4.0);
                    egui::Grid::new("tts-sliders").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.label(RichText::new(t.voice_stability).size(12.5).color(p.muted_fg));
                        crate::style::slider(ui, &mut c.stability, 0.0..=1.0, 0.01, Some(2));
                        ui.end_row();
                        ui.label(RichText::new(t.voice_similarity).size(12.5).color(p.muted_fg));
                        crate::style::slider(ui, &mut c.similarity, 0.0..=1.0, 0.01, Some(2));
                        ui.end_row();
                        ui.label(RichText::new(t.voice_volume).size(12.5).color(p.muted_fg));
                        crate::style::slider(ui, &mut c.volume, 0.0..=1.0, 0.01, Some(2));
                        ui.end_row();
                    });
                }
                ui.add_space(6.0);
                if crate::style::primary_button(ui, Some(Icon::SPEAKER_HIGH), t.voice_test).clicked() {
                    self.test = Some((t.voice_test_text.to_string(), c.clone()));
                }
            },
        );
        if load {
            self.load_voices(rt, state, c.clone(), ui.ctx());
        }

        // Talking.
        crate::style::section(ui, t.voice_talking, None, Some(t.voice_tip), |_| {}, |ui| {
            crate::style::toggle_row(ui, &mut c.enabled, t.voice_enabled);
            crate::style::field_row(ui, t.voice_speak, |ui| {
                let modes = ["voice", "all", "off"];
                let sel = modes.iter().position(|m| *m == c.speak_replies).unwrap_or(0);
                if let Some(i) = crate::style::segmented(ui, "tts-speak", &[t.voice_speak_voice, t.voice_speak_all, t.voice_speak_off], sel) {
                    c.speak_replies = modes[i].to_string();
                }
            });
            crate::style::toggle_row(ui, &mut c.auto_send, t.voice_auto_send);
            crate::style::toggle_row(ui, &mut c.conversation, t.voice_conversation);
            crate::style::toggle_row(ui, &mut c.auto_stop, t.voice_auto_stop);
            crate::style::toggle_row(ui, &mut c.mascot_voice, t.voice_mascot);
            crate::style::toggle_row(ui, &mut c.audio_tags, t.voice_tags);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(t.voice_max_chars).size(13.0).color(p.fg));
                ui.add(egui::DragValue::new(&mut c.max_chars).range(100..=5000).speed(10));
                ui.label(RichText::new(t.voice_chars).size(12.5).color(p.muted_fg));
            });
            ui.add_space(6.0);
            ui.add(egui::Label::new(RichText::new(t.voice_stt.replace("{x}", &stt_label)).size(12.5).color(p.muted_fg)).wrap());
        });
    }
}
