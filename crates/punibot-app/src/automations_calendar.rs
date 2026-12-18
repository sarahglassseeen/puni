//! Month calendar of the Automations page: planned runs (from the schedules)
//! and past runs (from each job's history) per day.

use chrono::{Datelike, Local, NaiveDate, TimeZone, Timelike};
use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, Sense, Stroke};
use punibot_core::cron_jobs::{self, CronJobItem};
use std::collections::{BTreeMap, BTreeSet};

use super::AutoTr;
use crate::style::{self, Palette};

/// Runs listed per day for the details (planned runs beyond this are "more").
const PER_DAY_CAP: usize = 24;
/// Runs drawn inside a day cell.
const IN_CELL: usize = 3;

#[derive(Clone)]
pub struct Entry {
    pub at_ms: i64,
    pub name: String,
    /// `None` for a planned run, else the recorded status (ok, error, …).
    pub status: Option<String>,
}

/// Entries of one month, cached until the data or the month changes.
struct Month {
    key: (i32, u32, u64),
    days: BTreeMap<NaiveDate, Vec<Entry>>,
    more: BTreeSet<NaiveDate>,
}

pub struct Calendar {
    pub year: i32,
    pub month: u32,
    pub selected: Option<NaiveDate>,
    cache: Option<Month>,
}

impl Default for Calendar {
    fn default() -> Self {
        let today = Local::now().date_naive();
        Self { year: today.year(), month: today.month(), selected: Some(today), cache: None }
    }
}

fn first_of(year: i32, month: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, 1).unwrap_or_default()
}

fn next_month(year: i32, month: u32) -> (i32, u32) {
    if month == 12 { (year + 1, 1) } else { (year, month + 1) }
}

fn prev_month(year: i32, month: u32) -> (i32, u32) {
    if month == 1 { (year - 1, 12) } else { (year, month - 1) }
}

fn midnight_ms(d: NaiveDate) -> i64 {
    Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap_or_default()).earliest().map(|x| x.timestamp_millis()).unwrap_or(0)
}

fn day_of(ms: i64) -> Option<NaiveDate> {
    Local.timestamp_millis_opt(ms).single().map(|d| d.date_naive())
}

pub fn status_color(p: &Palette, status: Option<&str>) -> Color32 {
    match status {
        None => p.link,
        Some("ok" | "quiet" | "nothing") => p.ok,
        Some("error") => p.danger,
        Some(_) => p.warn,
    }
}

fn hhmm(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|d| format!("{:02}:{:02}", d.hour(), d.minute())).unwrap_or_default()
}

/// Collects the month's runs: past ones from the run history, planned ones
/// from now on for enabled jobs.
fn build(jobs: &[CronJobItem], year: i32, month: u32, generation: u64) -> Month {
    let (ny, nm) = next_month(year, month);
    let from = midnight_ms(first_of(year, month));
    let to = midnight_ms(first_of(ny, nm));
    let now = chrono::Utc::now().timestamp_millis();
    let mut days: BTreeMap<NaiveDate, Vec<Entry>> = BTreeMap::new();
    let mut more = BTreeSet::new();
    for job in jobs {
        for r in job.run_history.iter().filter(|r| r.run_at_ms >= from && r.run_at_ms < to) {
            if let Some(d) = day_of(r.run_at_ms) {
                days.entry(d).or_default().push(Entry { at_ms: r.run_at_ms, name: job.name.clone(), status: Some(r.status.clone()) });
            }
        }
        if !job.enabled || to <= now {
            continue;
        }
        let planned = cron_jobs::planned_runs(&job.schedule, job.next_run_at_ms, from.max(now), to, PER_DAY_CAP);
        for at in planned.times {
            if let Some(d) = day_of(at) {
                days.entry(d).or_default().push(Entry { at_ms: at, name: job.name.clone(), status: None });
            }
        }
        more.extend(planned.more_on);
    }
    for list in days.values_mut() {
        list.sort_by_key(|e| e.at_ms);
    }
    Month { key: (year, month, generation), days, more }
}

/// One line of text cut to `width` with an ellipsis.
fn one_line(text: &str, width: f32, size: f32, color: Color32) -> LayoutJob {
    let mut job = LayoutJob::simple_singleline(text.to_string(), FontId::proportional(size), color);
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job
}

impl Calendar {
    /// Draws the month. `generation` changes whenever the job list was reloaded.
    pub fn ui(&mut self, ui: &mut egui::Ui, t: &AutoTr, jobs: &[CronJobItem], generation: u64) {
        let p = *style::palette(ui);
        let today = Local::now().date_naive();

        // Header: month title, previous/next, today.
        ui.horizontal(|ui| {
            if style::icon_button(ui, crate::icons::Icon::CHEVRON_LEFT, t.prev_month).clicked() {
                (self.year, self.month) = prev_month(self.year, self.month);
            }
            let months: Vec<&str> = t.month_names.split(',').collect();
            let title = t.month_title.replace("{month}", months.get(self.month as usize - 1).copied().unwrap_or("")).replace("{year}", &self.year.to_string());
            ui.label(RichText::new(title).family(crate::style::sb()).size(16.0));
            if style::icon_button(ui, crate::icons::Icon::CHEVRON_RIGHT, t.next_month).clicked() {
                (self.year, self.month) = next_month(self.year, self.month);
            }
            if (self.year, self.month) != (today.year(), today.month()) && style::pill(ui, t.today, true).clicked() {
                (self.year, self.month) = (today.year(), today.month());
                self.selected = Some(today);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for (label, color) in [(t.legend_failed, p.danger), (t.legend_done, p.ok), (t.legend_planned, p.link)] {
                    ui.label(RichText::new(label).small().weak());
                    crate::style::dot(ui, color);
                }
            });
        });
        ui.add_space(6.0);

        if self.cache.as_ref().is_none_or(|m| m.key != (self.year, self.month, generation)) {
            self.cache = Some(build(jobs, self.year, self.month, generation));
        }
        let Some(month) = self.cache.as_ref() else { return };

        // Weekday header, Monday first.
        let gap = 4.0;
        let width = ui.available_width().min(980.0);
        let cell_w = ((width - gap * 6.0) / 7.0).floor();
        let cell_h = 92.0;
        let names = super::automations_form::weekday_names(t);
        let (head, _) = ui.allocate_exact_size(egui::vec2(width, 18.0), Sense::hover());
        for (i, n) in names.iter().enumerate().take(7) {
            let x = head.left() + i as f32 * (cell_w + gap) + 6.0;
            ui.painter().text(egui::pos2(x, head.center().y), egui::Align2::LEFT_CENTER, *n, FontId::proportional(12.0), p.muted_fg);
        }

        let first = first_of(self.year, self.month);
        let offset = first.weekday().num_days_from_monday() as usize;
        let (ny, nm) = next_month(self.year, self.month);
        let days_in_month = (first_of(ny, nm) - first).num_days() as usize;
        let rows = (offset + days_in_month).div_ceil(7);
        let (grid, _) = ui.allocate_exact_size(egui::vec2(width, rows as f32 * (cell_h + gap)), Sense::hover());

        let mut clicked: Option<NaiveDate> = None;
        for i in 0..days_in_month {
            let Some(date) = first.checked_add_days(chrono::Days::new(i as u64)) else { continue };
            let slot = offset + i;
            let (row, col) = (slot / 7, slot % 7);
            let rect = egui::Rect::from_min_size(
                egui::pos2(grid.left() + col as f32 * (cell_w + gap), grid.top() + row as f32 * (cell_h + gap)),
                egui::vec2(cell_w, cell_h),
            );
            let resp = ui.interact(rect, egui::Id::unique(("auto-cal-day", date)), Sense::click());
            if resp.clicked() {
                clicked = Some(date);
            }
            let selected = self.selected == Some(date);
            let painter = ui.painter_at(rect);
            let fill = if selected {
                p.accent_soft
            } else if resp.hovered() {
                p.sidebar_hover
            } else {
                p.bg
            };
            painter.rect(rect, 9.0, fill, Stroke::new(1.0, if selected { p.accent } else { p.border }), egui::StrokeKind::Inside);

            // Day number; today sits in a filled Fox Amber circle.
            let num_pos = rect.left_top() + egui::vec2(14.0, 13.0);
            let past = date < today;
            if date == today {
                painter.circle_filled(num_pos, 10.0, p.accent);
            }
            let num_color = if date == today {
                p.primary_fg
            } else if past {
                p.muted_fg
            } else {
                p.fg
            };
            painter.text(num_pos, egui::Align2::CENTER_CENTER, date.day().to_string(), FontId::proportional(12.5), num_color);

            // Up to IN_CELL runs, then "+N".
            let entries = month.days.get(&date).map(Vec::as_slice).unwrap_or(&[]);
            let mut y = rect.top() + 28.0;
            for e in entries.iter().take(IN_CELL) {
                let color = status_color(&p, e.status.as_deref());
                painter.circle_filled(egui::pos2(rect.left() + 9.0, y + 7.0), 3.0, color);
                let text = format!("{} {}", hhmm(e.at_ms), e.name);
                let galley = painter.layout_job(one_line(&text, cell_w - 20.0, 11.5, if past { p.muted_fg } else { p.fg }));
                painter.galley(egui::pos2(rect.left() + 16.0, y), galley, p.fg);
                y += 16.0;
            }
            let extra = entries.len().saturating_sub(IN_CELL);
            if extra > 0 || month.more.contains(&date) {
                let label = if month.more.contains(&date) { t.more.replace("{n}", &format!("{extra}+")) } else { t.more.replace("{n}", &extra.to_string()) };
                painter.text(egui::pos2(rect.left() + 16.0, y), egui::Align2::LEFT_TOP, label, FontId::proportional(11.0), p.muted_fg);
            }
        }
        if let Some(d) = clicked {
            self.selected = Some(d);
        }

        // Details of the chosen day.
        ui.add_space(8.0);
        let Some(day) = self.selected.filter(|d| d.year() == self.year && d.month() == self.month) else {
            ui.label(RichText::new(t.pick_day).weak());
            return;
        };
        ui.label(RichText::new(day.format("%Y-%m-%d").to_string()).family(crate::style::sb()));
        let entries = month.days.get(&day).cloned().unwrap_or_default();
        if entries.is_empty() {
            ui.label(RichText::new(t.no_runs_day).weak());
        }
        for e in &entries {
            ui.horizontal(|ui| {
                crate::style::dot(ui, status_color(&p, e.status.as_deref()));
                ui.label(RichText::new(hhmm(e.at_ms)).monospace());
                ui.label(&e.name);
                let st = match e.status.as_deref() {
                    None => t.legend_planned,
                    Some(s) => super::status_word(t, s),
                };
                ui.label(RichText::new(st).small().weak());
            });
        }
        if month.more.contains(&day) {
            ui.label(RichText::new(t.more_runs).small().weak());
        }
        ui.label(RichText::new(t.cal_note).small().weak());
    }
}
