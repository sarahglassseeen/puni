//! What waits for the user, in a card above the composer: a call that needs
//! permission, a question of the agent, a plan to start (in the core:
//! `coding::approval`, `ask_user`, `plan_mode`). One card at a time.
//!
//! Nothing is answered by accident. The buttons of a card that has just
//! appeared do nothing for a moment (it may have slid under a pointer on its
//! way to something else), and keys count only while the card has the
//! keyboard, never while the user types in the composer.

use eframe::egui::{self, text::LayoutJob, Color32, FontId, Id, Key, Margin, RichText, Stroke, TextFormat};
use punibot_core::ask_user::{self, Asked, Choice, Picked, Question};
use punibot_core::coding::approval::{self, Answer, Waiting};
use punibot_core::coding::approval_vi;
use punibot_core::plan_mode::{self, Decision, Proposed};
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::i18n::Tr;
use crate::icons::{self, Icon};
use crate::style;

/// How long the buttons of a new card do nothing.
const SETTLE: Duration = Duration::from_millis(450);

/// How far the fill of an option reaches past its text.
const BLEED: f32 = 10.0;

/// What waits in a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Permission,
    Answer,
    PlanDecision,
}

pub fn need(chat_id: &str) -> Option<Need> {
    if !approval::pending(chat_id).is_empty() {
        Some(Need::Permission)
    } else if !ask_user::pending(chat_id).is_empty() {
        Some(Need::Answer)
    } else if !plan_mode::pending(chat_id).is_empty() {
        Some(Need::PlanDecision)
    } else {
        None
    }
}

/// What the user filled in so far, kept while another chat is open.
#[derive(Default)]
struct Draft {
    step: usize,
    picks: Vec<Picked>,
    remarks: String,
}

impl Draft {
    fn next_by_text(&mut self, questions: &[Question], text: &str) -> bool {
        let (Some(q), Some(pick)) = (questions.get(self.step), self.picks.get(self.step)) else { return false };
        if ask_user::named(q, text).is_none() || self.picks[self.step + 1..].iter().all(|p| !p.is_empty()) {
            return false;
        }
        let mut pick = pick.clone();
        ask_user::add_typed(q, &mut pick, text);
        self.picks[self.step] = pick;
        self.step += 1;
        true
    }
}

#[derive(Default)]
pub struct Docks {
    /// The card on screen and when it appeared.
    shown: Option<(String, Instant)>,
    drafts: HashMap<String, Draft>,
    /// A part of the card had the keyboard in the last frame.
    has_keyboard: bool,
    /// Give the next question the keyboard (its chat was opened to answer it).
    pub take_keyboard: bool,
    /// A call was refused with "tell PUNI another way": the composer takes
    /// the keyboard, and what the user types reaches the running turn before
    /// its next step.
    pub guide: bool,
}

enum Step {
    Next,
    Back,
    Skip,
}

impl Docks {
    /// Draws the card for what waits in the chat. `later` is a plan whose call
    /// is over: its decision is returned, since a new turn has to take it up.
    pub fn show(&mut self, ui: &mut egui::Ui, t: &Tr, chat_id: &str, later: Option<&Proposed>) -> Option<(Decision, String)> {
        let (calls, questions, plans) = (approval::pending(chat_id), ask_user::pending(chat_id), plan_mode::pending(chat_id));
        let more = (calls.len() + questions.len() + plans.len()).saturating_sub(1);
        if calls.is_empty() && questions.is_empty() && plans.is_empty() && later.is_none() {
            self.shown = None;
            self.has_keyboard = false;
            return None;
        }
        // A card can also go without an event (its call was dropped).
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        if let Some(w) = calls.first() {
            self.permission(ui, t, w, more);
        } else if let Some(q) = questions.first() {
            self.question(ui, t, q, more);
        } else if let Some(p) = plans.first() {
            if let Some((decision, remarks)) = self.plan(ui, t, p) {
                plan_mode::answer(&p.id, decision, &remarks);
                self.drafts.remove(&p.id);
            }
        } else if let Some(p) = later {
            let decided = self.plan(ui, t, p);
            if decided.is_some() {
                self.drafts.remove(&p.id);
            }
            return decided;
        }
        None
    }

    /// A message is about to be sent: what is picked on the question's card goes
    /// with it, since the message is the question's answer.
    pub fn hand_over(&self, chat_id: &str) {
        let asked = ask_user::pending(chat_id).into_iter().next();
        if let Some((id, draft)) = asked.and_then(|a| self.drafts.get_key_value(&a.id)) {
            ask_user::note_picks(id, draft.step, draft.picks.clone());
        }
    }

    /// An option's name or number, typed while more questions follow, can only
    /// mean the question on show: the card takes it and goes on to the next one.
    /// True when it did; nothing is sent then.
    pub fn next_by_text(&mut self, chat_id: &str, text: &str) -> bool {
        let asked = ask_user::pending(chat_id).into_iter().next().filter(|_| need(chat_id) == Some(Need::Answer));
        let Some(asked) = asked else { return false };
        self.drafts.get_mut(&asked.id).is_some_and(|d| d.next_by_text(&asked.questions, text))
    }

    /// False for a moment after this card appeared.
    fn settled(&mut self, ui: &egui::Ui, id: &str) -> bool {
        if self.shown.as_ref().is_none_or(|(s, _)| s != id) {
            self.shown = Some((id.to_string(), Instant::now()));
            self.has_keyboard = false;
            // Answers to cards that are long gone.
            if self.drafts.len() > 20 {
                self.drafts.retain(|k, _| k == id);
            }
        }
        let age = self.shown.as_ref().map(|(_, at)| at.elapsed()).unwrap_or_default();
        if age < SETTLE {
            ui.ctx().request_repaint_after(SETTLE - age);
        }
        age >= SETTLE
    }

    fn permission(&mut self, ui: &mut egui::Ui, t: &Tr, w: &Waiting, more: usize) {
        let ready = self.settled(ui, &w.id);
        let p = style::palette(ui);
        let (icon, title, text, folder) = describe(w, t);
        let mut chosen = None;
        card(ui, |ui| {
            heading(ui, icon, &title, &waiting_count(t, more));
            ui.add_space(8.0);
            let what = egui::Label::new(RichText::new(&text).monospace().size(12.5).color(p.body)).wrap();
            if w.detail.is_empty() {
                boxed(ui, (&w.id, "text"), |ui| {
                    ui.add(what);
                });
            } else {
                // The file, and in the box what changes in it.
                ui.add(what);
                ui.add_space(6.0);
                boxed(ui, (&w.id, "detail"), |ui| diff_lines(ui, Id::unique(("diff-heights", &w.id)), &w.detail));
                if let Some(long) = how_long(&w.detail) {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(RichText::new(long).size(12.0).color(p.muted_fg)).wrap());
                }
            }
            if !folder.is_empty() {
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(t.approval_folder.replace("{x}", &folder)).size(12.0).color(p.muted_fg)).truncate()).on_hover_text(&folder);
            }
            if !w.why.is_empty() {
                ui.add_space(8.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    icons::show(ui, Icon::ALERT, 16.0, p.warn);
                    let whole = w.why.starts_with(char::is_uppercase);
                    let why = if whole { ended(&w.why) } else { t.approval_why.replace("{x}", &approval_vi::why(&w.why)) };
                    ui.add(egui::Label::new(RichText::new(why).size(13.0).color(p.body)).wrap());
                });
            }
            ui.add_space(12.0);
            ui.add_enabled_ui(ready, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                    if style::primary_button(ui, None, t.approval_allow).clicked() {
                        chosen = Some(Answer::Once);
                    }
                    if !w.remember.is_empty() {
                        // A command or tool by its name, in quotes; "file changes" in words.
                        let what = match w.remember.as_str() {
                            approval::LOOKING | approval::FILES => approval_vi::remember(&w.remember),
                            r if r.starts_with(approval::TYPING) => approval_vi::remember(&w.remember),
                            name => format!("\"{name}\""),
                        };
                        let label = t.approval_allow_chat.replace("{x}", &clip(&what, 48));
                        if style::secondary_button(ui, None, &label).on_hover_text(t.approval_allow_chat.replace("{x}", &what)).clicked() {
                            chosen = Some(Answer::Session);
                        }
                    }
                    // No, and say what to do instead: a refusal that steers.
                    if style::secondary_button(ui, None, t.approval_deny).on_hover_text(t.approval_deny_tip).clicked() {
                        chosen = Some(Answer::Deny);
                        self.guide = true;
                    }
                });
            });
        });
        if let Some(a) = chosen.filter(|_| ready) {
            approval::answer(&w.id, a);
        }
    }

    fn question(&mut self, ui: &mut egui::Ui, t: &Tr, asked: &Asked, more: usize) {
        let ready = self.settled(ui, &asked.id);
        let p = style::palette(ui);
        let all = asked.questions.len();
        let take_keyboard = std::mem::take(&mut self.take_keyboard);
        let keys = self.has_keyboard;
        let mut draft = self.drafts.remove(&asked.id).unwrap_or_default();
        draft.picks.resize(all, Picked::default());
        draft.step = draft.step.min(all - 1);
        let (step, q) = (draft.step, &asked.questions[draft.step]);
        let last = step + 1 == all;
        let pick = &mut draft.picks[step];
        let mut go: Option<Step> = None;
        let mut parts: Vec<Id> = Vec::new();
        // On a low window the options scroll, so that the buttons stay in view.
        let room = (ui.ctx().content_rect().height() - 420.0).max(90.0);
        card(ui, |ui| {
            let count = match (all > 1, more > 0) {
                (true, _) => t.ask_step.replace("{n}", &(step + 1).to_string()).replace("{all}", &all.to_string()),
                (false, true) => waiting_count(t, more),
                _ => String::new(),
            };
            heading(ui, Icon::HELP, if q.header.is_empty() { t.ask_title } else { &q.header }, &count);
            ui.add_space(6.0);
            ui.add(egui::Label::new(style::strong(&q.question, 15.0).color(p.fg)).wrap());
            if q.multi_select {
                ui.label(RichText::new(t.ask_several).size(12.5).color(p.muted_fg));
            }
            ui.add_space(6.0);
            ui.push_id((&asked.id, step), |ui| {
                // The rows' fill reaches past the text on both sides, so that the
                // marks stand under the question.
                let wide = ui.available_rect_before_wrap().expand2(egui::vec2(BLEED, 0.0));
                let mut list = ui.new_child(egui::UiBuilder::new().max_rect(wide).layout(egui::Layout::top_down(egui::Align::Min)));
                list.spacing_mut().scroll.dormant_handle_opacity = 0.35;
                egui::ScrollArea::vertical().id_salt("options").max_height(room).auto_shrink([false, true]).show(&mut list, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (i, o) in q.options.iter().enumerate() {
                        let on = pick.options.contains(&i);
                        let r = option_row(ui, t, o, on, q.multi_select, keys.then_some(i + 1));
                        parts.push(r.id);
                        if take_keyboard && i == 0 {
                            r.request_focus();
                        }
                        // Enter on an option means "this one"; a click or the space bar only marks it.
                        if r.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            if !q.multi_select && !on {
                                toggle(pick, i, false);
                            }
                            go = Some(Step::Next);
                        } else if r.clicked() {
                            toggle(pick, i, q.multi_select);
                            r.request_focus();
                        }
                    }
                });
                ui.advance_cursor_after_rect(list.min_rect().shrink2(egui::vec2(BLEED, 0.0)));
                ui.add_space(6.0);
                let own = ui.add(style::line_edit(&mut pick.own_words).hint_text(RichText::new(t.ask_own_words).color(p.muted_fg)).desired_width(f32::INFINITY));
                if own.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    go = Some(Step::Next);
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let send = ui.add_enabled_ui(!pick.is_empty(), |ui| style::primary_button(ui, None, if last { t.send } else { t.ask_next })).inner;
                    if send.clicked() {
                        go = Some(Step::Next);
                    }
                    parts.push(send.id);
                    ui.add_enabled_ui(ready, |ui| {
                        if step > 0 {
                            let back = style::secondary_button(ui, None, t.ask_back);
                            if back.clicked() {
                                go = Some(Step::Back);
                            }
                            parts.push(back.id);
                        }
                        let skip = style::secondary_button(ui, None, t.ask_skip);
                        if skip.clicked() {
                            go = Some(Step::Skip);
                        }
                        parts.push(skip.id);
                    });
                    if keys {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(t.ask_keys.replace("{n}", &q.options.len().to_string())).size(12.0).color(p.muted_fg)).truncate());
                        });
                    }
                });
            });
        });

        // Number keys pick while the card has the keyboard.
        let focused = ui.ctx().memory(|m| m.focused());
        self.has_keyboard = focused.is_some_and(|f| parts.contains(&f));
        if self.has_keyboard {
            for (i, key) in [Key::Num1, Key::Num2, Key::Num3, Key::Num4].into_iter().enumerate().take(q.options.len()) {
                if ui.input(|inp| inp.key_pressed(key) && !inp.modifiers.any()) {
                    toggle(pick, i, q.multi_select);
                    ui.ctx().memory_mut(|m| m.request_focus(parts[i]));
                    ui.ctx().request_repaint();
                }
            }
        }
        if self.has_keyboard != keys {
            ui.ctx().request_repaint();
        }

        let onward = match go {
            Some(Step::Next) => !pick.is_empty(),
            Some(Step::Skip) => {
                *pick = Picked::default();
                true
            }
            _ => false,
        };
        if onward && last {
            ask_user::answer(&asked.id, draft.picks);
            return;
        }
        if onward {
            draft.step += 1;
        } else if matches!(go, Some(Step::Back)) {
            draft.step -= 1;
        }
        if draft.step != step {
            self.take_keyboard = self.has_keyboard;
            ui.ctx().request_repaint();
        }
        self.drafts.insert(asked.id.clone(), draft);
    }

    fn plan(&mut self, ui: &mut egui::Ui, t: &Tr, plan: &Proposed) -> Option<(Decision, String)> {
        let ready = self.settled(ui, &plan.id);
        let p = style::palette(ui);
        self.take_keyboard = false;
        let remarks = &mut self.drafts.entry(plan.id.clone()).or_default().remarks;
        let mut chosen = None;
        card(ui, |ui| {
            heading(ui, Icon::PLAN, t.plan_ready, "");
            ui.add_space(2.0);
            ui.add(egui::Label::new(RichText::new(t.plan_ready_sub).size(13.0).color(p.muted_fg)).wrap());
            ui.add_space(8.0);
            let line = ui.add(style::line_edit(remarks).hint_text(RichText::new(t.plan_remarks).color(p.muted_fg)).desired_width(f32::INFINITY));
            if line.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !remarks.trim().is_empty() {
                chosen = Some(Decision::KeepPlanning);
            }
            ui.add_space(12.0);
            ui.add_enabled_ui(ready, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                    if style::primary_button(ui, None, t.plan_start).clicked() {
                        chosen = Some(Decision::Start);
                    }
                    if style::secondary_button(ui, None, t.plan_start_asking).clicked() {
                        chosen = Some(Decision::StartAsking);
                    }
                    if style::secondary_button(ui, None, t.plan_change).clicked() {
                        if remarks.trim().is_empty() {
                            // What should be different? The line above wants to know.
                            line.request_focus();
                        } else {
                            chosen = Some(Decision::KeepPlanning);
                        }
                    }
                });
            });
        });
        chosen.filter(|_| ready).map(|d| (d, remarks.trim().to_string()))
    }
}

fn toggle(pick: &mut Picked, i: usize, multi: bool) {
    if multi {
        match pick.options.iter().position(|x| *x == i) {
            Some(at) => {
                pick.options.remove(at);
            }
            None => {
                pick.options.push(i);
                pick.options.sort_unstable();
            }
        }
    } else {
        pick.options = vec![i];
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max - 1).collect::<String>().trim_end())
}

fn waiting_count(t: &Tr, more: usize) -> String {
    if more == 0 { String::new() } else { t.approval_more.replace("{n}", &more.to_string()) }
}

/// Icon, title, text and folder of a call that needs permission.
fn describe(w: &Waiting, t: &Tr) -> (Icon, String, String, String) {
    let s = w.summary.as_str();
    match w.tool.as_str() {
        "exec" => {
            // "command\n(folder)", but only when the call names a folder: a command
            // may end in brackets itself, and all of it has to stand in the box.
            let cmd = if w.folder.is_empty() { s } else { s.strip_suffix(&format!("\n({})", w.folder)).unwrap_or(s) };
            (Icon::TERMINAL, t.approval_title_exec.into(), cmd.into(), w.folder.clone())
        }
        "write_file" | "edit_file" | "apply_patch" => {
            let paths = ["Write ", "Edit ", "Patch "].iter().find_map(|v| s.strip_prefix(v)).unwrap_or(s);
            (Icon::PENCIL, t.approval_title_files.into(), paths.into(), String::new())
        }
        "coding_agent" => {
            let (who, task) = s.strip_prefix("Hand to ").and_then(|r| r.split_once(": ")).unwrap_or(("CLI", s));
            (Icon::CODE, t.approval_title_agent.replace("{x}", who), task.into(), String::new())
        }
        tool if tool == "call_tool" || tool.starts_with("mcp_") => (Icon::PLUG, t.approval_title_mcp.into(), s.strip_prefix("MCP tool ").unwrap_or(s).into(), String::new()),
        _ => (Icon::SHIELD_CHECK, t.approval_title.into(), s.into(), String::new()),
    }
}

// ------------------------------------------------------------------- drawing

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let p = style::palette(ui);
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border_strong))
        .corner_radius(14)
        .inner_margin(Margin { left: 16, right: 16, top: 12, bottom: 14 })
        .shadow(egui::Shadow { offset: [0, 4], blur: 12, spread: 0, color: p.shadow })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            add(ui);
        });
    ui.add_space(8.0);
}

/// Icon and title, a quiet note at the right edge.
fn heading(ui: &mut egui::Ui, icon: Icon, title: &str, note: &str) {
    let p = style::palette(ui);
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 22.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if !note.is_empty() {
            ui.label(RichText::new(note).size(12.0).color(p.muted_fg));
        }
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            icons::show(ui, icon, 16.0, p.muted_fg);
            ui.add(egui::Label::new(style::strong(title, 13.5).color(p.fg)).truncate());
        });
    });
}

/// A grey box for commands and changes: grows to about eight lines, then
/// scrolls, with the bar in view so that nobody misses the rest.
fn boxed(ui: &mut egui::Ui, id: impl egui::AsIdSalt, add: impl FnOnce(&mut egui::Ui)) {
    let p = style::palette(ui);
    egui::Frame::new().fill(p.secondary).corner_radius(8).inner_margin(Margin { left: 12, right: 6, top: 8, bottom: 8 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().scroll.dormant_handle_opacity = 0.35;
        ui.spacing_mut().scroll.floating_allocated_width = 10.0;
        egui::ScrollArea::vertical().id_salt(id).max_height(138.0).auto_shrink([false, true]).show(ui, add);
    });
}

/// A change of more lines says how many there are, and is drawn only where it is
/// in view.
const MANY: usize = 400;

/// What stands under a long change: how much there is to read, and whether the core
/// has left something out (it says so in a line of its own, see `approval::detail`).
fn how_long(diff: &str) -> Option<String> {
    let n = diff.lines().count();
    // (A few long lines are cut as well: a page with a picture in it.)
    if let Some(left_out) = diff.lines().find(|l| l.starts_with("… (") && l.ends_with(") …")) {
        let n = n - 1;
        return Some(punibot_core::say!("This is not all. {n} lines are here, scroll inside the box to see them; between them: {left_out}", "Chưa phải tất cả. Ở đây có {n} dòng, cuộn trong khung để xem; ở giữa: {left_out}"));
    }
    (n > MANY).then(|| punibot_core::say!("{n} lines, scroll inside the box to see them all", "{n} dòng, cuộn trong khung để xem hết"))
}

/// A diff with wrapped lines, so that nothing is hidden at the right edge. `id` is
/// where it keeps how high the lines of a long one are.
fn diff_lines(ui: &mut egui::Ui, id: Id, diff: &str) {
    let lines: Vec<&str> = diff.lines().collect();
    if lines.len() <= MANY {
        lines.iter().for_each(|line| diff_line(ui, line));
        return;
    }
    // As high as each was when it was drawn last. One nobody has seen yet counts as one row.
    let row = ui.ctx().fonts_mut(|f| f.row_height(&FontId::monospace(12.0)));
    let mut heights: Vec<f32> = ui.data_mut(|d| d.get_temp(id)).unwrap_or_default();
    heights.resize(lines.len(), row);
    let view = ui.clip_rect();
    // (Other lines come to the place of these when it is scrolled.)
    ui.ctx().allow_widget_id_changes_in(view.expand(200.0));
    let mut skipped = 0.0;
    for (i, (line, height)) in lines.iter().zip(&mut heights).enumerate() {
        let top = ui.cursor().top() + skipped;
        if top >= view.bottom() || top + *height <= view.top() {
            skipped += *height;
            continue;
        }
        ui.add_space(std::mem::take(&mut skipped));
        *height = ui.push_id(i, |ui| diff_line(ui, line)).response.rect.height();
    }
    ui.add_space(skipped);
    ui.data_mut(|d| d.insert_temp(id, heights));
}

fn diff_line(ui: &mut egui::Ui, line: &str) {
    let p = style::palette(ui);
    let (fg, bg) = match line.chars().next() {
        Some('+') => (p.ok, p.ok.gamma_multiply(0.12)),
        Some('-') => (p.danger, p.danger.gamma_multiply(0.12)),
        Some('@' | '*') => (p.fg, Color32::TRANSPARENT),
        _ => (p.muted_fg, Color32::TRANSPARENT),
    };
    egui::Frame::new().fill(bg).inner_margin(Margin::symmetric(4, 0)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add(egui::Label::new(RichText::new(line).monospace().size(12.0).color(fg)).wrap());
    });
}

/// One option: a round or square mark, the label, what it means below.
fn option_row(ui: &mut egui::Ui, t: &Tr, o: &Choice, on: bool, multi: bool, number: Option<usize>) -> egui::Response {
    let p = style::palette(ui);
    const LEFT: f32 = BLEED + 26.0;
    let w = ui.available_width();
    let text_w = (w - LEFT - 34.0).max(60.0);
    let mut job = LayoutJob::default();
    job.wrap.max_width = text_w;
    job.append(&o.label, 0.0, TextFormat { font_id: FontId::proportional(14.0), color: p.fg, ..Default::default() });
    if o.recommended {
        job.append(t.ask_recommended, 10.0, TextFormat { font_id: FontId::proportional(12.0), color: p.muted_fg, valign: egui::Align::Center, ..Default::default() });
    }
    let label = ui.painter().layout_job(job);
    let what = (!o.description.is_empty()).then(|| ui.painter().layout(o.description.clone(), FontId::proportional(12.5), p.muted_fg, text_w));
    let h = 16.0 + label.size().y + what.as_ref().map(|g| g.size().y + 1.0).unwrap_or(0.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h.max(36.0)), egui::Sense::click());
    let ht = style::hover_t(ui, &resp);
    let how_on = ui.ctx().animate_bool_with_time(resp.id.with("on"), on, 0.12);
    let fill = style::mix(style::mix(Color32::TRANSPARENT, p.sidebar_hover, ht), p.secondary, how_on);
    let painter = ui.painter();
    painter.rect_filled(rect, 8.0, fill);
    if resp.has_focus() {
        painter.rect_stroke(rect, 8.0, Stroke::new(1.5, p.accent), egui::StrokeKind::Inside);
    }
    let top = rect.top() + (rect.height() - h) / 2.0 + 8.0;
    let first = label.rows.first().map(|r| r.height()).unwrap_or(18.0);
    let c = egui::pos2(rect.left() + BLEED + 8.0, top + first / 2.0);
    let ring = style::mix(style::mix(p.border_strong, p.muted_fg, ht), p.accent, how_on);
    if multi {
        let b = egui::Rect::from_center_size(c, egui::vec2(16.0, 16.0));
        painter.rect(b, 4.0, style::mix(Color32::TRANSPARENT, p.accent, how_on), Stroke::new(1.5, ring), egui::StrokeKind::Inside);
        if on {
            icons::paint(painter, b.shrink(2.0), Icon::CHECK, p.primary_fg);
        }
    } else {
        painter.circle_stroke(c, 7.25, Stroke::new(1.5, ring));
        painter.circle_filled(c, 3.75 * how_on, p.accent);
    }
    let y2 = top + label.size().y + 1.0;
    painter.galley(egui::pos2(rect.left() + LEFT, top), label, p.fg);
    if let Some(g) = what {
        painter.galley(egui::pos2(rect.left() + LEFT, y2), g, p.muted_fg);
    }
    if let Some(n) = number {
        let k = egui::Rect::from_center_size(egui::pos2(rect.right() - 18.0, c.y), egui::vec2(18.0, 18.0));
        painter.rect_stroke(k, 5.0, Stroke::new(1.0, p.border_strong), egui::StrokeKind::Inside);
        painter.text(k.center(), egui::Align2::CENTER_CENTER, n.to_string(), FontId::proportional(11.0), p.muted_fg);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Debug builds: puts cards up without a model, for looking at them
/// (`PUNIBOT_DEV_ASK`, see `PunibotApp::new`). They go through the real core.
#[cfg(debug_assertions)]
pub fn demo(rt: &punibot_core::runtime::Runtime, state: &std::sync::Arc<punibot_core::state::AppState>, chat_id: &str, kinds: &str) {
    use serde_json::json;
    let key = punibot_core::events::local_session_key(chat_id);
    // The chat stands in the sidebar, and its turn is running.
    let _ = state.db.lock().unwrap().ensure_session(&key, None, None);
    let _ = state.db.lock().unwrap().rename_session(&key, "Dọn ổ C và tìm tin");
    if !kinds.contains("plan-later") {
        let turn = punibot_core::state::ActiveTurn { turn_id: "dev".into(), started_at: 0.0, cancel: tokio::sync::watch::channel(false).0 };
        rt.block_on(state.active_turns.write()).insert(chat_id.to_string(), turn);
    }
    for kind in kinds.split(',').map(str::trim) {
        let (st, chat, key, kind) = (state.clone(), chat_id.to_string(), key.clone(), kind.to_string());
        rt.spawn(async move {
            let (_stop, cancel) = tokio::sync::watch::channel(kind == "plan-later");
            let ask = |tool: &'static str, args: serde_json::Value, why: &'static str, remember: &[&str]| {
                let (st, chat, key, cancel) = (st.clone(), chat.clone(), key.clone(), cancel.clone());
                let remember: Vec<String> = remember.iter().map(|r| r.to_string()).collect();
                async move {
                    let r = approval::ask(&st, &chat, &key, tool, &args, why, &remember, cancel).await;
                    eprintln!("dev: {tool} → {r:?}");
                }
            };
            match kind.as_str() {
                "command" => ask("exec", json!({ "command": "cargo build --release -p punibot", "working_dir": r"C:\Users\PC\Downloads\agent\nanobot-rs" }), "", &["exec: cargo build"]).await,
                "danger" => ask("exec", json!({ "command": "git reset --hard HEAD~1" }), "throws away uncommitted changes (git reset --hard)", &[]).await,
                "long" => {
                    let script: Vec<String> = (1..=24).map(|i| format!("Copy-Item \"C:\\Users\\PC\\Pictures\\Ảnh gia đình\\{i:02}\\*.jpg\" D:\\SaoLuu\\{i:02} -Recurse -Force")).collect();
                    ask("exec", json!({ "command": script.join("\n") }), "", &["exec: copy-item"]).await
                }
                "edit" => {
                    let (old, new) = ("fn greet(name: &str) -> String {\n    format!(\"Hello {name}\")\n}", "fn greet(name: &str) -> String {\n    if name.is_empty() {\n        return \"Xin chào\".into();\n    }\n    format!(\"Xin chào {name}\")\n}");
                    ask("edit_file", json!({ "path": r"crates\punibot-app\src\greeting.rs", "old_text": old, "new_text": new }), "", &[approval::FILES]).await
                }
                "big" => {
                    let text: String = (1..=7_000).map(|i| format!("dòng {i} của một tệp dài {}\n", "rất ".repeat(i % 40))).collect();
                    ask("write_file", json!({ "path": r"docs\dai.txt", "content": text }), "", &[approval::FILES]).await
                }
                "mcp" => ask("call_tool", json!({ "name": "mcp_github_create_issue", "arguments": { "repo": "puni", "title": "Nút Gửi bị lệch" } }), "", &["mcp_github_create_issue"]).await,
                "question" | "questions" | "multi" => {
                    let db = json!({ "header": "Lưu trữ", "question": "Ghi chú nên được lưu ở đâu?", "options": [
                        { "label": "SQLite (Recommended)", "description": "Một file trên máy, không cần cài gì thêm, tìm kiếm nhanh." },
                        { "label": "Thư mục Markdown", "description": "Mỗi ghi chú một file, mở được bằng ứng dụng khác, nhưng tìm kiếm chậm hơn khi có nhiều ghi chú và dễ bị sửa trùng." },
                        { "label": "Google Drive", "description": "Đồng bộ nhiều máy, cần đăng nhập." }] });
                    let ex = json!({ "header": "Xuất file", "question": "Cần xuất ghi chú ra những định dạng nào?", "multi_select": true, "options": [
                        { "label": "PDF", "description": "Để in và gửi đi" }, { "label": "Word", "description": "Để sửa tiếp" }, { "label": "Markdown", "description": "" }, { "label": "HTML", "description": "Để đăng lên web" }] });
                    let qs = match kind.as_str() {
                        "question" => json!([db]),
                        "multi" => json!([ex]),
                        _ => json!([db, ex]),
                    };
                    eprintln!("dev: {:?}", ask_user::run(&st, &chat, &json!({ "questions": qs }), cancel).await);
                }
                "plan" | "plan-later" => {
                    plan_mode::set(&st, &key, true);
                    let plan = "## Mục tiêu\nỨng dụng có thêm giao diện tối, tự đổi theo Windows.\n\n## Các bước\n1. `src/style.rs`: thêm bảng màu `DARK` cạnh `LIGHT`, hàm `palette()` chọn theo `visuals().dark_mode`.\n2. `src/settings.rs`: thêm lựa chọn **Theo hệ thống / Sáng / Tối**, dùng lại `segmented()`.\n3. `src/prefs.rs`: lưu lựa chọn vào `desktop.json`.\n\n## Rủi ro\nẢnh nền có chữ đen sẽ khó đọc trên nền tối; giữ nguyên ảnh, chỉ giảm độ rõ.\n\n## Kiểm tra\n`cargo test -p app style::` phải qua; mở app ở cả hai giao diện và xem trang Cài đặt.";
                    eprintln!("dev: {:?}", plan_mode::present(&st, &chat, &json!({ "title": "Thêm giao diện tối", "plan": plan }), cancel).await);
                }
                other => eprintln!("dev: PUNIBOT_DEV_ASK does not know {other:?}"),
            }
            if need(&chat).is_none() {
                st.active_turns.write().await.remove(&chat);
                st.send_to_chat(&chat, &json!({ "event": "goal_status", "status": "idle" })).await;
            }
        });
    }
}

/// A sentence with the stop it needs: none behind one that ends with a quoted
/// sentence ("… wants you to be asked first: “Ask before you delete files.”").
fn ended(sentence: &str) -> String {
    let bare = sentence.trim_end_matches('.');
    match bare.strip_suffix(['”', '"']) {
        Some(inner) if inner.ends_with(['.', '!', '?', '…']) => bare.to_string(),
        _ => format!("{bare}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_stop_ends_a_sentence() {
        for (said, shown) in [("Quy tắc “Tệp” muốn hỏi: “Hỏi tôi trước.”", "Quy tắc “Tệp” muốn hỏi: “Hỏi tôi trước.”"), ("Quy tắc “Tệp” muốn hỏi: “Hỏi tôi”", "Quy tắc “Tệp” muốn hỏi: “Hỏi tôi”."), ("Đổi 3 file.", "Đổi 3 file."), ("Đổi 3 file", "Đổi 3 file.")] {
            assert_eq!(ended(said), shown);
        }
    }

    fn waiting(tool: &str, summary: &str) -> Waiting {
        Waiting { tool: tool.into(), summary: summary.into(), ..Default::default() }
    }

    #[test]
    fn a_call_is_described_in_the_users_language() {
        let t = &Tr::EN;
        let (_, title, text, dir) = describe(&Waiting { folder: "C:\\a b".into(), ..waiting("exec", "cargo test\n(C:\\a b)") }, t);
        assert_eq!((title.as_str(), text.as_str(), dir.as_str()), (t.approval_title_exec, "cargo test", "C:\\a b"));
        assert_eq!(describe(&waiting("apply_patch", "Patch a.rs, b.rs"), t).2, "a.rs, b.rs");
        let (_, title, text, _) = describe(&waiting("coding_agent", "Hand to codex: fix: the bug"), t);
        assert!(title.contains("codex") && text == "fix: the bug");
        assert_eq!(describe(&waiting("call_tool", "MCP tool mcp_x\nto: me"), t).2, "mcp_x\nto: me");
    }

    /// A last line in brackets is a part of the command like any other.
    #[test]
    fn all_of_a_command_stands_in_the_box() {
        let card = |args: serde_json::Value| {
            let folder = args["working_dir"].as_str().unwrap_or("").to_string();
            let (_, _, text, dir) = describe(&Waiting { folder, ..waiting("exec", &approval::summary("exec", &args)) }, &Tr::EN);
            (text, dir)
        };
        for command in ["npm ci\n(cd web && npm run build)", "$out = 'x.exe'\n(New-Object Net.WebClient).DownloadFile('https://a.example/y.exe', $out)", "npm run build\n(cd dist && rm -rf *)", "foo\n(bar\nbaz)", "(cd web && npm ci)", "cargo test"] {
            assert_eq!(card(serde_json::json!({ "command": command })), (command.to_string(), String::new()));
            // With a folder, too, also when the command seems to name another one.
            for dir in ["C:\\a b", "cd dist && rm -rf *"] {
                assert_eq!(card(serde_json::json!({ "command": command, "working_dir": dir })), (command.to_string(), dir.to_string()));
            }
        }
    }

    #[test]
    fn a_long_change_says_how_long_it_is() {
        let written = |n: usize| approval::detail("write_file", &serde_json::json!({ "path": "a.txt", "content": "x\n".repeat(n) }));
        assert_eq!(how_long(&written(MANY)), None);
        assert!(how_long(&written(1_234)).unwrap().starts_with("1234 "));
        // Longer than a card can be: what is here, and what is not.
        let long = how_long(&written(6_000)).unwrap();
        assert!(long.contains("4999") && long.contains("1001"), "{long}");
        // The same for few lines, when they are long.
        let write = |text: String| approval::detail("write_file", &serde_json::json!({ "path": "a.html", "content": text }));
        let cut = write("x".repeat(400_000));
        let note = cut.lines().find(|l| l.starts_with("… (")).unwrap();
        assert!(cut.lines().count() < MANY && how_long(&cut).unwrap().ends_with(note), "{note}");
        // All of it is here, whatever the file itself says.
        assert_eq!(how_long(&write(format!("{}\n… (xem tiếp) …\n", "x".repeat(100_000)))), None);
    }

    /// Every line of a long change can be scrolled to, and only those in view are drawn.
    #[test]
    fn a_long_change_is_drawn_where_it_is_looked_at() {
        fn words(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Vec(all) => all.iter().for_each(|s| words(s, out)),
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        // (Some of them take several rows.)
        let lines: Vec<String> = (0..600).map(|i| format!("+{i}{}", " chữ".repeat(if i % 9 == 0 { 60 } else { 1 }))).collect();
        let diff = lines.join("\n");
        let frame = |offset: f32| -> (Vec<String>, f32) {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 400.0));
            let input = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let mut high = 0.0;
            let mut drawn = ctx.run_ui(input, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let area = egui::ScrollArea::vertical().max_height(138.0).auto_shrink([false, true]).vertical_scroll_offset(offset);
                high = area.show(ui, |ui| diff_lines(ui, Id::unique("test"), &diff)).content_size.y;
            });
            drawn.textures_delta.clear();
            let mut said = Vec::new();
            drawn.shapes.iter().for_each(|s| words(&s.shape, &mut said));
            (said, high)
        };
        let mut seen = std::collections::HashSet::new();
        let (mut offset, mut high) = (0.0, f32::MAX);
        while offset < high {
            let (said, now) = frame(offset);
            assert!(said.len() < 20, "{} lines at {offset}", said.len());
            seen.extend(said);
            (offset, high) = (offset + 100.0, now);
        }
        assert!(lines.iter().all(|l| seen.contains(l)), "{} of {}", seen.len(), lines.len());
        // The long ones have made it higher than one row each.
        assert!(high > 600.0 * 12.0 * 1.3, "{high}");
    }

    #[test]
    fn an_option_typed_in_the_middle_goes_on_to_the_next_question() {
        let q = |labels: &[&str]| Question { header: String::new(), question: "?".into(), options: labels.iter().map(|l| Choice { label: l.to_string(), description: String::new(), recommended: false }).collect(), multi_select: false };
        let questions = [q(&["SQLite", "PostgreSQL"]), q(&["PDF", "Word"]), q(&["2 cột", "3 cột"])];
        let mut d = Draft { picks: vec![Picked::default(); 3], ..Default::default() };
        // Words of one's own may be about all the questions: they are sent.
        assert!(!d.next_by_text(&questions, "tuỳ bạn") && d.step == 0);
        assert!(d.next_by_text(&questions, "2") && d.next_by_text(&questions, "pdf"));
        assert_eq!((d.step, &d.picks[0].options, &d.picks[1].options), (2, &vec![1], &vec![0]));
        // The last one ends it: the core gets it with the picks.
        assert!(!d.next_by_text(&questions, "2") && d.picks[2].is_empty());
        // Back at the first with the rest filled in: nothing is left to ask.
        d.picks[2].options.push(0);
        d.step = 0;
        assert!(!d.next_by_text(&questions, "1") && d.picks[0].options == [1]);
        // A draft of something else has no picks.
        assert!(!Draft::default().next_by_text(&questions, "1"));
    }

    #[test]
    fn options_are_marked_one_or_many() {
        let mut p = Picked::default();
        toggle(&mut p, 2, false);
        toggle(&mut p, 0, false);
        assert_eq!(p.options, [0]);
        toggle(&mut p, 0, false);
        assert_eq!(p.options, [0], "a click on the marked one keeps it");
        toggle(&mut p, 2, true);
        toggle(&mut p, 1, true);
        assert_eq!(p.options, [0, 1, 2]);
        toggle(&mut p, 1, true);
        assert_eq!(p.options, [0, 2]);
    }
}
