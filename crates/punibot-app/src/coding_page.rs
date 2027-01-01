//! Settings → Coding: the coding helpers (`tools.coding`), the coding CLIs
//! installed on this computer with their sign-in state, and importing (and
//! keeping in sync) conversations of other coding CLIs (`foreign`).

use eframe::egui::{self, RichText};
use punibot_core::coding::{cli_agents, foreign};
use punibot_core::config::Config;
use punibot_core::state::AppState;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::i18n::Tr;
use crate::icons::Icon;
use punibot_core::runtime::Runtime;

/// Conversations of one source as listed, and which of them were imported.
#[derive(Default, Clone)]
struct Listing {
    sessions: Vec<foreign::ForeignSession>,
    imported: HashSet<String>,
}

#[derive(Default)]
pub struct CodingPage {
    clis: Arc<Mutex<Option<Vec<cli_agents::CliStatus>>>>,
    clis_loading: Arc<Mutex<bool>>,
    /// The conversations of the chosen source (`None`: all), and whether a
    /// listing is being read.
    sessions: Arc<Mutex<Option<Listing>>>,
    loading: Arc<Mutex<bool>>,
    /// Counts the listings started: one that ends after a newer one began
    /// (another chip clicked while it was read) is thrown away.
    listing_gen: Arc<AtomicU64>,
    /// The sources with conversations here, and how many each has.
    counts: Arc<Mutex<Option<Vec<(&'static str, usize)>>>>,
    source: Option<&'static str>,
    /// Conversations being imported or synced (`ForeignSession::key`): their
    /// button waits, so a double click does not make two chats of one.
    busy: Arc<Mutex<HashSet<String>>>,
    message: Arc<Mutex<Option<String>>>,
    verify_cmd: Option<String>,
}

impl CodingPage {
    fn load_clis(&self, ctx: &egui::Context, fresh: bool) {
        let mut loading = self.clis_loading.lock().unwrap();
        if *loading {
            return;
        }
        *loading = true;
        let (clis, flag, ctx) = (self.clis.clone(), self.clis_loading.clone(), ctx.clone());
        std::thread::spawn(move || {
            if fresh {
                cli_agents::forget_cache();
            }
            let list = cli_agents::detect_cached();
            *clis.lock().unwrap() = Some(list);
            *flag.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }

    /// Reads the counts and the chosen source's conversations on a thread.
    /// `clear`: the list shown is another source's, so it goes at once.
    fn load_sessions(&self, ctx: &egui::Context, state: &Arc<AppState>, clear: bool) {
        let (sessions, counts, loading, latest, ctx, source, state) = (self.sessions.clone(), self.counts.clone(), self.loading.clone(), self.listing_gen.clone(), ctx.clone(), self.source, state.clone());
        let this = {
            let mut shown = sessions.lock().unwrap();
            if clear {
                *shown = None;
            }
            *loading.lock().unwrap() = true;
            latest.fetch_add(1, Ordering::SeqCst) + 1
        };
        std::thread::spawn(move || {
            *counts.lock().unwrap() = Some(foreign::counts());
            ctx.request_repaint();
            let list = foreign::list_from(None, source, 30);
            // Imported, and that chat was not deleted since (else it is imported anew).
            let exists = |chat: String| state.db.lock().unwrap().session_exists(&punibot_core::events::local_session_key(&chat));
            let imported = list.iter().filter(|s| foreign::imported_chat(s).is_some_and(&exists)).map(|s| s.key()).collect();
            let mut shown = sessions.lock().unwrap();
            if latest.load(Ordering::SeqCst) != this {
                return;
            }
            *shown = Some(Listing { sessions: list, imported });
            *loading.lock().unwrap() = false;
            ctx.request_repaint();
        });
    }

    pub fn show(&mut self, ui: &mut egui::Ui, t: &Tr, rt: &Runtime, state: &Arc<AppState>, cfg: &mut Config) {
        let p = *crate::style::palette(ui);
        if self.clis.lock().unwrap().is_none() {
            self.load_clis(ui.ctx(), false);
        }
        if self.sessions.lock().unwrap().is_none() && !*self.loading.lock().unwrap() {
            self.load_sessions(ui.ctx(), state, false);
        }
        if let Some(m) = self.message.lock().unwrap().clone() {
            ui.horizontal(|ui| {
                crate::icons::show(ui, Icon::INFO, 16.0, p.muted_fg);
                ui.add(egui::Label::new(RichText::new(m).size(12.5).color(p.fg)).wrap());
            });
            ui.add_space(8.0);
        }
        let c = &mut cfg.tools.coding;

        crate::style::section(ui, t.coding_features, None, Some(t.coding_features_help), |_| {}, |ui| {
            crate::style::toggle_row(ui, &mut c.project_instructions, t.coding_instructions);
            crate::style::toggle_row(ui, &mut c.verify, t.coding_verify);
            if c.verify {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(28.0);
                    ui.label(RichText::new(t.coding_verify_cmd).size(12.5).color(p.muted_fg));
                    let cmd = self.verify_cmd.get_or_insert_with(|| c.verify_command.clone());
                    if ui.add(crate::style::line_edit(cmd).hint_text(t.coding_verify_cmd_hint).desired_width(crate::style::fit(ui, 260.0))).changed() {
                        c.verify_command = cmd.trim().to_string();
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_space(28.0);
                    ui.label(RichText::new(t.coding_verify_rounds).size(12.5).color(p.muted_fg));
                    ui.add(egui::DragValue::new(&mut c.verify_fix_rounds).range(1..=5));
                    ui.add_space(12.0);
                    ui.label(RichText::new(t.coding_verify_timeout).size(12.5).color(p.muted_fg));
                    ui.add(egui::DragValue::new(&mut c.verify_timeout).range(10..=1800).suffix(" s"));
                });
                if c.verify_command.is_empty() {
                    let mut tests = c.verify_tests != "off";
                    crate::style::toggle_row(ui, &mut tests, t.coding_verify_tests);
                    c.verify_tests = if tests { "related" } else { "off" }.into();
                }
            }
            crate::style::toggle_row(ui, &mut c.check_edits, t.coding_check_edits);
            crate::style::toggle_row(ui, &mut c.double_check, t.coding_double_check);
            crate::style::field_row(ui, t.coding_approval, |ui| {
                let modes = ["auto", "smart", "ask"];
                let sel = modes.iter().position(|m| *m == c.approval).unwrap_or(0);
                if let Some(i) = crate::style::segmented(ui, "approval-mode", &[t.coding_approval_auto, t.coding_approval_smart, t.coding_approval_ask], sel) {
                    c.approval = modes[i].to_string();
                }
            });
            let what = match c.approval.as_str() {
                "smart" => t.coding_approval_help_smart,
                "ask" => t.coding_approval_help_ask,
                _ => t.coding_approval_help_auto,
            };
            ui.add(egui::Label::new(RichText::new(what).size(12.5).color(p.body)).wrap());
            ui.add(egui::Label::new(RichText::new(t.coding_approval_help).size(12.0).color(p.muted_fg)).wrap());
            crate::style::toggle_row(ui, &mut c.checkpoints, t.coding_checkpoints);
            crate::style::toggle_row(ui, &mut c.todo, t.coding_todo);
            crate::style::toggle_row(ui, &mut c.git, t.coding_git);
            crate::style::toggle_row(ui, &mut c.lsp, t.coding_lsp);
            crate::style::toggle_row(ui, &mut c.cli_agents, t.coding_cli_tool);
            if c.cli_agents {
                ui.horizontal(|ui| {
                    ui.add_space(28.0);
                    ui.label(RichText::new(t.coding_cli_timeout).size(12.5).color(p.muted_fg));
                    let mut minutes = (c.cli_agent_timeout / 60).max(1);
                    if ui.add(egui::DragValue::new(&mut minutes).range(1..=240)).changed() {
                        c.cli_agent_timeout = minutes * 60;
                    }
                });
            }
            ui.add_space(6.0);
            let h = &c.hooks;
            let summary = t
                .coding_hooks
                .replace("{pre}", &h.pre_tool.len().to_string())
                .replace("{post}", &h.post_tool.len().to_string())
                .replace("{stop}", &h.stop.len().to_string());
            ui.add(egui::Label::new(RichText::new(summary).size(12.5).color(p.muted_fg)).wrap());
        });

        let loading = *self.clis_loading.lock().unwrap();
        let mut refresh = false;
        crate::style::section(
            ui,
            t.coding_clis,
            None,
            Some(t.coding_clis_help),
            |ui| {
                if loading {
                    crate::style::spinner(ui, 14.0);
                } else if crate::style::secondary_button(ui, Some(Icon::REFRESH), t.coding_refresh).clicked() {
                    refresh = true;
                }
            },
            |ui| {
                let list = self.clis.lock().unwrap().clone();
                let Some(list) = list else {
                    ui.label(RichText::new(t.coding_checking).color(p.muted_fg));
                    return;
                };
                for s in &list {
                    let agent = cli_agents::find_agent(s.id);
                    crate::style::card(ui, |ui| {
                        ui.horizontal(|ui| {
                            let installed = s.path.is_some();
                            let (dot, status) = match (installed, s.signed_in) {
                                (false, _) => (p.muted_fg, t.coding_not_installed.to_string()),
                                (true, Some(true)) => (p.ok, if s.account.is_empty() { t.coding_signed_in.to_string() } else { format!("{}: {}", t.coding_signed_in, s.account) }),
                                (true, Some(false)) => (p.warn, t.coding_not_signed_in.to_string()),
                                (true, None) => (p.muted_fg, if s.account.is_empty() { t.coding_installed.to_string() } else { format!("{}: {}", t.coding_installed, s.account) }),
                            };
                            let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, dot);
                            // Leave room for the buttons on the right.
                            let text_w = (ui.available_width() - 190.0).max(120.0);
                            ui.vertical(|ui| {
                                ui.set_max_width(text_w);
                                ui.horizontal(|ui| {
                                    ui.label(crate::style::strong(s.label, 14.0).color(p.fg));
                                    if !s.version.is_empty() {
                                        ui.label(RichText::new(&s.version).size(12.0).color(p.muted_fg));
                                    }
                                });
                                ui.add(egui::Label::new(RichText::new(status).size(12.5).color(p.muted_fg)).truncate());
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let Some(a) = agent else { return };
                                if installed {
                                    let label = if s.signed_in == Some(true) { t.coding_sign_in_again } else { t.coding_sign_in };
                                    if crate::style::secondary_button(ui, Some(Icon::IMPORT), label).on_hover_text(a.login).clicked() {
                                        let msg = match cli_agents::open_login(a.id) {
                                            Ok(()) => t.coding_terminal_opened.to_string(),
                                            Err(e) => format!("{}: {e}", t.error),
                                        };
                                        *self.message.lock().unwrap() = Some(msg);
                                    }
                                } else if let Some(pkg) = a.npm {
                                    if crate::style::secondary_button(ui, Some(Icon::DOWNLOAD), t.coding_install).on_hover_text(format!("npm install -g {pkg}")).clicked() {
                                        let msg = match cli_agents::open_install(a.id) {
                                            Ok(()) => t.coding_terminal_opened.to_string(),
                                            Err(e) => format!("{}: {e}", t.error),
                                        };
                                        *self.message.lock().unwrap() = Some(msg);
                                    }
                                }
                                if crate::style::icon_button(ui, Icon::GLOBE, t.coding_website).clicked() {
                                    crate::platform::open_url(a.homepage);
                                }
                            });
                        });
                    });
                }
            },
        );
        if refresh {
            self.load_clis(ui.ctx(), true);
        }

        let mut reload_sessions = false;
        let mut refreshed = false;
        crate::style::section(
            ui,
            t.coding_import,
            None,
            Some(t.coding_import_help),
            |ui| {
                if crate::style::icon_button(ui, Icon::REFRESH, t.coding_refresh).clicked() {
                    refreshed = true;
                }
            },
            |ui| {
                // One chip per source that has conversations here.
                let counts = self.counts.lock().unwrap().clone().unwrap_or_default();
                if !counts.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        let total: usize = counts.iter().map(|(_, n)| n).sum();
                        let mut on = self.source.is_none();
                        if crate::style::toggle_pill(ui, &mut on, &format!("{} · {total}", t.coding_import_all)).clicked() && self.source.is_some() {
                            self.source = None;
                            reload_sessions = true;
                        }
                        for (id, n) in &counts {
                            let mut on = self.source == Some(*id);
                            if crate::style::toggle_pill(ui, &mut on, &format!("{} · {n}", foreign::source_label(id))).clicked() && self.source != Some(*id) {
                                self.source = Some(*id);
                                reload_sessions = true;
                            }
                        }
                    });
                    ui.add_space(8.0);
                }
                // Keeping the chosen source in sync by itself.
                if let Some(src) = self.source {
                    let label = foreign::source_label(src);
                    let mut on = c.sync_sources.iter().any(|s| s == src);
                    if crate::style::toggle_row(ui, &mut on, t.coding_sync_auto.replace("{source}", label)).on_hover_text(t.coding_sync_auto_help.replace("{source}", label)).changed() {
                        c.sync_sources.retain(|s| s != src);
                        if on {
                            c.sync_sources.push(src.to_string());
                        }
                    }
                    ui.add(egui::Label::new(RichText::new(t.coding_sync_auto_help.replace("{source}", label)).size(12.0).color(p.muted_fg)).wrap());
                    ui.add_space(8.0);
                }
                let loading = *self.loading.lock().unwrap();
                let listing = self.sessions.lock().unwrap().clone().unwrap_or_default();
                if listing.sessions.is_empty() {
                    if loading {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(14.0));
                            ui.label(RichText::new(t.coding_import_loading).size(12.5).color(p.muted_fg));
                        });
                    } else if let Some(src) = self.source {
                        // Its chip counts files: some hold no conversation (helpers' sessions, empty ones).
                        crate::style::empty_state(ui, Icon::ARROW_SQUARE_IN, &t.coding_import_none_in.replace("{source}", foreign::source_label(src)));
                    } else {
                        crate::style::empty_state(ui, Icon::ARROW_SQUARE_IN, t.coding_import_none);
                    }
                    return;
                }
                for s in listing.sessions.iter().take(30) {
                    let done = listing.imported.contains(&s.key());
                    let busy = self.busy.lock().unwrap().contains(&s.key());
                    crate::style::card(ui, |ui| {
                        ui.horizontal(|ui| {
                            let text_w = (ui.available_width() - 120.0).max(120.0);
                            ui.vertical(|ui| {
                                ui.set_max_width(text_w);
                                let title = if s.title.is_empty() { "(untitled)" } else { s.title.as_str() };
                                ui.add(egui::Label::new(RichText::new(title).size(13.5).color(p.fg)).truncate());
                                let when = chrono::DateTime::from_timestamp_millis(s.modified_ms)
                                    .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
                                    .unwrap_or_default();
                                let mark = if done { format!(" · {}", t.coding_imported_mark) } else { String::new() };
                                ui.add(
                                    egui::Label::new(RichText::new(format!("{} · {when} · {}{mark} · {}", s.source_label(), t.coding_turns.replace("{n}", &s.turns.to_string()), s.cwd)).size(12.0).color(p.muted_fg))
                                        .truncate(),
                                );
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let (icon, label) = if done { (Icon::REFRESH, t.coding_sync_btn) } else { (Icon::ARROW_SQUARE_IN, t.coding_import_btn) };
                                if ui.add_enabled_ui(!busy, |ui| crate::style::secondary_button(ui, Some(icon), label)).inner.clicked() && self.busy.lock().unwrap().insert(s.key()) {
                                    let (st, sess, msg, ctx, list, busy) = (state.clone(), s.clone(), self.message.clone(), ui.ctx().clone(), self.sessions.clone(), self.busy.clone());
                                    let (ok_text, synced, same, err_text) = (t.coding_imported.to_string(), t.coding_synced.to_string(), t.coding_up_to_date.to_string(), t.error.to_string());
                                    rt.spawn(async move {
                                        let name = if sess.title.is_empty() { "(untitled)".to_string() } else { sess.title.clone() };
                                        let text = match foreign::import(&st, &sess).await {
                                            Ok(done) if done.existed && done.added == 0 => same.replace("{title}", &name),
                                            Ok(done) if done.existed => synced.replace("{title}", &name).replace("{n}", &done.added.to_string()),
                                            Ok(_) => {
                                                if let Some(l) = list.lock().unwrap().as_mut() {
                                                    l.imported.insert(sess.key());
                                                }
                                                ok_text.replace("{title}", &name)
                                            }
                                            Err(e) => format!("{err_text}: {e}"),
                                        };
                                        busy.lock().unwrap().remove(&sess.key());
                                        *msg.lock().unwrap() = Some(text);
                                        ctx.request_repaint();
                                    });
                                }
                            });
                        });
                    });
                }
            },
        );
        if reload_sessions || refreshed {
            // Another source: its list replaces the one shown, with the spinner meanwhile.
            self.load_sessions(ui.ctx(), state, reload_sessions);
        }
    }
}
