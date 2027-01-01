//! The create/edit form of the Automations page, and schedules in words.

use chrono::{Datelike, Local, TimeZone, Timelike};
use eframe::egui::{self, RichText};
use punibot_core::cron_jobs::{self, CronJobItem, CronScheduleSpec, JobDraft};

use super::AutoTr;
use crate::style;

/// Seconds in each interval unit offered by the form (seconds, minutes, hours, days).
const UNIT_SECS: [i64; 4] = [1, 60, 3600, 86_400];
const DAY_NAMES: [&str; 7] = ["MON", "TUE", "WED", "THU", "FRI", "SAT", "SUN"];

/// What the schedule picker shows. Daily/Weekly/Monthly are stored as cron.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Once,
    Every,
    Daily,
    Weekly,
    Monthly,
    Cron,
}

/// A calendar pattern recognised in a cron expression.
#[derive(Debug, PartialEq)]
pub enum Simple {
    Daily { hour: u32, minute: u32 },
    /// Days Monday..Sunday.
    Weekly { hour: u32, minute: u32, days: [bool; 7] },
    Monthly { hour: u32, minute: u32, day: u32 },
    Hourly { minute: u32 },
}

/// Parses a day-of-week field (standard numbering 0-7 with Sunday = 0 or 7,
/// or names) into Monday..Sunday flags.
fn parse_days(field: &str, names_only: bool) -> Option<[bool; 7]> {
    let index = |s: &str| -> Option<usize> {
        if let Some(i) = DAY_NAMES.iter().position(|d| s.eq_ignore_ascii_case(d)) {
            return Some(i);
        }
        if names_only {
            return None;
        }
        // 1 = Monday … 6 = Saturday, 0 and 7 = Sunday.
        s.parse::<usize>().ok().filter(|n| *n <= 7).map(|n| (n + 6) % 7)
    };
    let mut days = [false; 7];
    for part in field.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (index(a)?, index(b)?);
                // "FRI-SUN" and "5-7" run through the week's end.
                let mut i = a;
                loop {
                    days[i] = true;
                    if i == b {
                        break;
                    }
                    i = (i + 1) % 7;
                }
            }
            None => days[index(part)?] = true,
        }
    }
    days.iter().any(|d| *d).then_some(days)
}

/// Recognises daily, weekly, monthly and hourly cron expressions.
pub fn parse_simple(expr: &str) -> Option<Simple> {
    let mut f: Vec<&str> = expr.split_whitespace().collect();
    // Six fields (seconds first, the `cron` crate's own format): only names are unambiguous.
    let names_only = f.len() == 6;
    if names_only {
        if f[0] != "0" {
            return None;
        }
        f.remove(0);
    }
    if f.len() != 5 || f[3] != "*" {
        return None;
    }
    let minute = f[0].parse::<u32>().ok().filter(|m| *m < 60)?;
    let any = |s: &str| s == "*" || s == "?";
    if f[1] == "*" {
        return (any(f[2]) && any(f[4])).then_some(Simple::Hourly { minute });
    }
    let hour = f[1].parse::<u32>().ok().filter(|h| *h < 24)?;
    match (any(f[2]), any(f[4])) {
        (true, true) => Some(Simple::Daily { hour, minute }),
        (true, false) => {
            let days = parse_days(f[4], names_only)?;
            Some(if days.iter().all(|d| *d) { Simple::Daily { hour, minute } } else { Simple::Weekly { hour, minute, days } })
        }
        (false, true) => f[2].parse::<u32>().ok().filter(|d| (1..=31).contains(d)).map(|day| Simple::Monthly { hour, minute, day }),
        _ => None,
    }
}

/// Largest unit that divides an interval exactly: (count, unit index).
fn split_interval(ms: i64) -> (i64, usize) {
    let secs = (ms / 1000).max(1);
    for u in (0..UNIT_SECS.len()).rev() {
        if secs % UNIT_SECS[u] == 0 {
            return (secs / UNIT_SECS[u], u);
        }
    }
    (secs, 0)
}

fn unit_word(t: &AutoTr, u: usize) -> &'static str {
    [t.unit_sec, t.unit_min, t.unit_hour, t.unit_day][u.min(3)]
}

pub fn fmt_local(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

pub fn weekday_names(t: &AutoTr) -> Vec<&'static str> {
    t.weekdays_short.split(',').collect()
}

/// A schedule in words, in the interface language.
pub fn schedule_words(t: &AutoTr, s: &CronScheduleSpec) -> String {
    let hm = |h: u32, m: u32| format!("{h:02}:{m:02}");
    let text = match s.kind.as_str() {
        "at" => t.w_once.replace("{t}", &s.at_ms.map(fmt_local).unwrap_or_default()),
        "every" => {
            let (n, u) = split_interval(s.every_ms.unwrap_or(0));
            t.w_every.replace("{n}", &n.to_string()).replace("{unit}", unit_word(t, u))
        }
        _ => {
            let expr = s.expr.as_deref().unwrap_or("");
            match parse_simple(expr) {
                Some(Simple::Daily { hour, minute }) => t.w_daily.replace("{t}", &hm(hour, minute)),
                Some(Simple::Weekly { hour, minute, days }) if days == [true, true, true, true, true, false, false] => {
                    t.w_weekdays.replace("{t}", &hm(hour, minute))
                }
                Some(Simple::Weekly { hour, minute, days }) => {
                    let names = weekday_names(t);
                    let list: Vec<&str> = days.iter().enumerate().filter(|(_, on)| **on).map(|(i, _)| names.get(i).copied().unwrap_or("?")).collect();
                    t.w_weekly.replace("{days}", &list.join(", ")).replace("{t}", &hm(hour, minute))
                }
                Some(Simple::Monthly { hour, minute, day }) => t.w_monthly.replace("{d}", &day.to_string()).replace("{t}", &hm(hour, minute)),
                Some(Simple::Hourly { minute }) => t.w_hourly.replace("{m}", &format!("{minute:02}")),
                None => t.w_cron.replace("{expr}", expr),
            }
        }
    };
    match s.tz.as_deref().map(str::trim).filter(|z| !z.is_empty() && s.kind == "cron") {
        Some(z) => format!("{text} ({z})"),
        None => text,
    }
}

/// "HH:MM" (one-digit hours allowed) → (hour, minute).
fn parse_hm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m) = (h.trim().parse::<u32>().ok()?, m.trim().parse::<u32>().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// State of the create/edit dialog.
pub struct JobForm {
    /// Id of the job being edited; `None` creates a new one.
    pub editing: Option<String>,
    /// Filled from a model draft: the dialog says so.
    pub from_draft: bool,
    pub name: String,
    pub message: String,
    pub kind: Kind,
    pub date: String,
    pub time: String,
    pub every_n: i64,
    pub every_unit: usize,
    /// Monday..Sunday.
    pub days: [bool; 7],
    pub day_of_month: u32,
    pub expr: String,
    pub tz: String,
    /// Chat the job reports to; `None` gives the job its own chat.
    pub target: Option<String>,
    pub error: Option<String>,
    /// For a cron expression with both a day of the month and a weekday: only days
    /// that fit both. A job made up to version 0.7.2 wants that without a word.
    both_days: bool,
}

impl JobForm {
    pub fn new() -> Self {
        let tomorrow = Local::now().date_naive().succ_opt().unwrap_or_else(|| Local::now().date_naive());
        Self {
            editing: None,
            from_draft: false,
            name: String::new(),
            message: String::new(),
            kind: Kind::Daily,
            date: tomorrow.format("%Y-%m-%d").to_string(),
            time: "09:00".into(),
            every_n: 1,
            every_unit: 2,
            days: [true, true, true, true, true, false, false],
            day_of_month: 1,
            expr: "0 9 * * *".into(),
            tz: String::new(),
            target: None,
            error: None,
            both_days: false,
        }
    }

    pub fn from_job(job: &CronJobItem) -> Self {
        let mut f = Self::new();
        f.editing = Some(job.id.clone());
        f.name = job.name.clone();
        f.message = job.message.clone();
        f.target = job.session_key.clone();
        f.load_schedule(&job.schedule);
        f
    }

    pub fn from_draft(d: &JobDraft) -> Self {
        let mut f = Self::new();
        f.from_draft = true;
        f.name = d.name.clone();
        f.message = d.message.clone();
        f.load_schedule(&d.schedule);
        f
    }

    /// Sets the picker fields from a stored schedule.
    fn load_schedule(&mut self, s: &CronScheduleSpec) {
        // An older job says so of one day, too: that was never meant for a second one.
        self.both_days = s.both_days && cron_jobs::needs_both_days(s).is_some();
        match s.kind.as_str() {
            "at" => {
                self.kind = Kind::Once;
                if let Some(d) = s.at_ms.and_then(|ms| Local.timestamp_millis_opt(ms).single()) {
                    self.date = d.format("%Y-%m-%d").to_string();
                    self.time = d.format("%H:%M").to_string();
                }
            }
            "every" => {
                self.kind = Kind::Every;
                let (n, u) = split_interval(s.every_ms.unwrap_or(3_600_000));
                self.every_n = n;
                self.every_unit = u;
            }
            _ => {
                let expr = s.expr.clone().unwrap_or_default();
                self.tz = s.tz.clone().unwrap_or_default();
                self.expr = expr.clone();
                let hm = |h: u32, m: u32| format!("{h:02}:{m:02}");
                match parse_simple(&expr) {
                    Some(Simple::Daily { hour, minute }) => {
                        self.kind = Kind::Daily;
                        self.time = hm(hour, minute);
                    }
                    Some(Simple::Weekly { hour, minute, days }) => {
                        self.kind = Kind::Weekly;
                        self.time = hm(hour, minute);
                        self.days = days;
                    }
                    Some(Simple::Monthly { hour, minute, day }) => {
                        self.kind = Kind::Monthly;
                        self.time = hm(hour, minute);
                        self.day_of_month = day;
                    }
                    _ => self.kind = Kind::Cron,
                }
            }
        }
    }

    /// Whether the cron field names both a day of the month and a weekday, and how
    /// they go together is not settled by cron itself (as it is for `*/2`).
    fn names_both_days(&self) -> bool {
        let typed = CronScheduleSpec { kind: "cron".into(), expr: Some(self.expr.clone()), ..Default::default() };
        cron_jobs::needs_both_days(&typed) == Some(false)
    }

    /// The schedule the fields describe, or a message saying what is wrong.
    pub fn schedule(&self, t: &AutoTr) -> Result<CronScheduleSpec, String> {
        let tz = Some(self.tz.trim().to_string()).filter(|z| !z.is_empty());
        let cron = |expr: String| CronScheduleSpec { kind: "cron".into(), expr: Some(expr), tz: tz.clone(), ..Default::default() };
        let spec = match self.kind {
            Kind::Once => {
                if chrono::NaiveDate::parse_from_str(self.date.trim(), "%Y-%m-%d").is_err() {
                    return Err(t.err_date.into());
                }
                let (h, m) = parse_hm(&self.time).ok_or(t.err_time)?;
                let at_ms = cron_jobs::parse_local_datetime(&format!("{} {h:02}:{m:02}", self.date.trim()))?;
                if at_ms <= chrono::Utc::now().timestamp_millis() {
                    return Err(t.err_future.into());
                }
                CronScheduleSpec { kind: "at".into(), at_ms: Some(at_ms), ..Default::default() }
            }
            Kind::Every => {
                if self.every_n <= 0 {
                    return Err(t.err_interval.into());
                }
                CronScheduleSpec { kind: "every".into(), every_ms: Some(self.every_n * UNIT_SECS[self.every_unit.min(3)] * 1000), ..Default::default() }
            }
            Kind::Daily => {
                let (h, m) = parse_hm(&self.time).ok_or(t.err_time)?;
                cron(format!("{m} {h} * * *"))
            }
            Kind::Weekly => {
                let (h, m) = parse_hm(&self.time).ok_or(t.err_time)?;
                if !self.days.iter().any(|d| *d) {
                    return Err(t.err_days.into());
                }
                let days = if self.days == [true, true, true, true, true, false, false] {
                    "MON-FRI".to_string()
                } else {
                    DAY_NAMES.iter().zip(self.days).filter(|(_, on)| *on).map(|(d, _)| *d).collect::<Vec<_>>().join(",")
                };
                cron(format!("{m} {h} * * {days}"))
            }
            Kind::Monthly => {
                let (h, m) = parse_hm(&self.time).ok_or(t.err_time)?;
                cron(format!("{m} {h} {} * *", self.day_of_month.clamp(1, 31)))
            }
            Kind::Cron => CronScheduleSpec { both_days: self.both_days, ..cron(self.expr.trim().to_string()) },
        };
        cron_jobs::validate_schedule(&spec)?;
        Ok(spec)
    }

    /// Checks the whole form before saving.
    pub fn validate(&self, t: &AutoTr) -> Result<CronScheduleSpec, String> {
        if self.name.trim().is_empty() {
            return Err(t.err_name.into());
        }
        if self.message.trim().is_empty() {
            return Err(t.err_message.into());
        }
        self.schedule(t)
    }

    /// Draws the form fields. `chats` are (session key, label) pairs.
    pub fn ui(&mut self, ui: &mut egui::Ui, t: &AutoTr, chats: &[(String, String)]) {
        let p = style::palette(ui);
        let field_w = 420.0;
        // Three grids share one label column width so the fields line up.
        let label_w = 110.0;
        egui::Grid::new("auto-form-text").num_columns(2).spacing([12.0, 8.0]).min_col_width(label_w).show(ui, |ui| {
            ui.label(t.name);
            ui.add(crate::style::line_edit(&mut self.name).desired_width(field_w));
            ui.end_row();

            ui.label(t.message);
            ui.add(egui::TextEdit::multiline(&mut self.message).hint_text(t.message_hint).desired_rows(3).desired_width(field_w));
            ui.end_row();
        });
        ui.add_space(4.0);
        ui.label(t.schedule);
        crate::style::seg_track(ui, |ui| {
            {
                for (k, label) in [
                    (Kind::Once, t.kind_once),
                    (Kind::Every, t.kind_every),
                    (Kind::Daily, t.kind_daily),
                    (Kind::Weekly, t.kind_weekly),
                    (Kind::Monthly, t.kind_monthly),
                    (Kind::Cron, t.kind_cron),
                ] {
                    if crate::style::seg_chip(ui, self.kind == k, label).clicked() && self.kind != k {
                        // Carry the current schedule over to the cron field.
                        if k == Kind::Cron {
                            if let Ok(s) = self.schedule(t) {
                                if let Some(e) = s.expr {
                                    self.expr = e;
                                }
                            }
                        }
                        self.kind = k;
                    }
                }
            }
        });
        ui.add_space(4.0);
        egui::Grid::new("auto-form-schedule").num_columns(2).spacing([12.0, 8.0]).min_col_width(label_w).show(ui, |ui| {
            match self.kind {
                Kind::Once => {
                    ui.label(t.date);
                    ui.add(crate::style::line_edit(&mut self.date).hint_text("YYYY-MM-DD").desired_width(120.0));
                    ui.end_row();
                    ui.label(t.time);
                    ui.add(crate::style::line_edit(&mut self.time).hint_text("HH:MM").desired_width(120.0));
                    ui.end_row();
                }
                Kind::Every => {
                    ui.label(t.every);
                    ui.horizontal(|ui| {
                        ui.add(egui::DragValue::new(&mut self.every_n).range(1..=100_000));
                        crate::style::combo("auto-unit").selected_text(unit_word(t, self.every_unit)).show_ui(ui, |ui| {
                            for u in 0..UNIT_SECS.len() {
                                crate::style::menu_value(ui, &mut self.every_unit, u, unit_word(t, u));
                            }
                        });
                    });
                    ui.end_row();
                }
                Kind::Daily | Kind::Weekly | Kind::Monthly => {
                    if self.kind == Kind::Weekly {
                        ui.label(t.days);
                        ui.horizontal(|ui| {
                            for (i, name) in weekday_names(t).iter().enumerate().take(7) {
                                crate::style::toggle_pill(ui, &mut self.days[i], *name);
                            }
                        });
                        ui.end_row();
                    }
                    if self.kind == Kind::Monthly {
                        ui.label(t.day_of_month);
                        ui.add(egui::DragValue::new(&mut self.day_of_month).range(1..=31));
                        ui.end_row();
                    }
                    ui.label(t.time);
                    ui.add(crate::style::line_edit(&mut self.time).hint_text("HH:MM").desired_width(120.0));
                    ui.end_row();
                }
                Kind::Cron => {
                    ui.label(t.cron_expr);
                    ui.vertical(|ui| {
                        ui.add(crate::style::line_edit(&mut self.expr).font(egui::TextStyle::Monospace).hint_text("30 8 * * 1-5").desired_width(field_w));
                        ui.label(RichText::new(t.cron_help).small().weak());
                        if self.names_both_days() {
                            crate::style::check(ui, &mut self.both_days, t.both_days);
                        }
                    });
                    ui.end_row();
                }
            }
            if !matches!(self.kind, Kind::Once | Kind::Every) {
                ui.label(t.timezone);
                ui.add(crate::style::line_edit(&mut self.tz).hint_text(t.tz_hint.replace("{tz}", &cron_jobs::local_zone_name())).desired_width(field_w));
                ui.end_row();
            }

            ui.label(t.target);
            let label = |key: &Option<String>| match key {
                None => t.own_chat.to_string(),
                Some(k) => chats.iter().find(|(ck, _)| ck == k).map(|(_, l)| l.clone()).unwrap_or_else(|| k.clone()),
            };
            crate::style::combo("auto-target").width(field_w).selected_text(label(&self.target)).show_ui(ui, |ui| {
                crate::style::menu_value(ui, &mut self.target, None, t.own_chat);
                for (k, l) in chats {
                    crate::style::menu_value(ui, &mut self.target, Some(k.clone()), l);
                }
            });
            ui.end_row();
        });

        // Live check of the schedule: the next run, or what is wrong.
        ui.add_space(4.0);
        match self.schedule(t) {
            Ok(s) => match cron_jobs::compute_next_run(&s, chrono::Utc::now().timestamp_millis()) {
                Some(next) => {
                    ui.label(RichText::new(format!("{}{} · {}", schedule_words(t, &s), super::days_words(t, &s), t.preview_next.replace("{t}", &fmt_local(next)))).small().color(p.muted_fg));
                }
                None => {
                    ui.label(RichText::new(t.never_runs).small().color(p.warn));
                }
            },
            Err(e) => {
                ui.label(RichText::new(e).small().color(p.warn));
            }
        }
    }
}

/// "Today 08:30", or the date for other days.
pub fn when_words(t: &AutoTr, ms: i64) -> String {
    let Some(d) = Local.timestamp_millis_opt(ms).single() else { return String::new() };
    let today = Local::now().date_naive();
    let time = format!("{:02}:{:02}", d.hour(), d.minute());
    if d.date_naive() == today {
        format!("{} {time}", t.today)
    } else if d.date_naive() == today.succ_opt().unwrap_or(today) {
        format!("{} {time}", t.tomorrow)
    } else if d.year() == today.year() {
        // Month name for "Dec 7"-style dates (first three letters).
        let mon: String = t.month_names.split(',').nth(d.month0() as usize).unwrap_or("").chars().take(3).collect();
        let date = t.short_date.replace("{d}", &d.day().to_string()).replace("{m}", &d.month().to_string()).replace("{mon}", &mon);
        format!("{date} {time}")
    } else {
        d.format("%Y-%m-%d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_patterns() {
        assert_eq!(parse_simple("30 8 * * *"), Some(Simple::Daily { hour: 8, minute: 30 }));
        assert_eq!(parse_simple("30 8 * * 1-5"), Some(Simple::Weekly { hour: 8, minute: 30, days: [true, true, true, true, true, false, false] }));
        assert_eq!(parse_simple("30 8 * * MON-FRI"), parse_simple("30 8 * * 1-5"));
        assert_eq!(parse_simple("0 9 * * 0"), Some(Simple::Weekly { hour: 9, minute: 0, days: [false, false, false, false, false, false, true] }));
        assert_eq!(parse_simple("0 9 * * FRI-SUN"), Some(Simple::Weekly { hour: 9, minute: 0, days: [false, false, false, false, true, true, true] }));
        assert_eq!(parse_simple("0 9 15 * *"), Some(Simple::Monthly { hour: 9, minute: 0, day: 15 }));
        assert_eq!(parse_simple("5 * * * *"), Some(Simple::Hourly { minute: 5 }));
        assert_eq!(parse_simple("0 0 9 * * MON"), Some(Simple::Weekly { hour: 9, minute: 0, days: [true, false, false, false, false, false, false] }));
        // Six-field numeric weekdays use another numbering: not recognised.
        assert_eq!(parse_simple("0 0 9 * * 2"), None);
        assert_eq!(parse_simple("*/5 * * * *"), None);
        assert_eq!(parse_simple("0 9 1 1 *"), None);
    }

    #[test]
    fn form_round_trip() {
        let t = &AutoTr::EN;
        for expr in ["30 8 * * MON-FRI", "0 9 * * MON,WED", "15 7 * * *", "0 6 1 * *"] {
            let job = CronScheduleSpec { kind: "cron".into(), expr: Some(expr.into()), ..Default::default() };
            let mut f = JobForm::new();
            f.load_schedule(&job);
            assert_eq!(f.schedule(t).unwrap().expr.as_deref(), Some(expr), "{expr}");
        }
        assert_eq!(schedule_words(t, &CronScheduleSpec { kind: "cron".into(), expr: Some("30 8 * * 1-5".into()), ..Default::default() }), "Weekdays at 08:30");
        assert_eq!(schedule_words(t, &CronScheduleSpec { kind: "every".into(), every_ms: Some(7_200_000), ..Default::default() }), "Every 2 hours");
    }

    fn texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Vec(all) => all.iter().for_each(|s| texts(s, out)),
            egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos + t.galley.rect.center().to_vec2())),
            _ => {}
        }
    }

    /// An older job wants days that fit both, and the page had nothing to change it
    /// with; nor could the first Monday of the month be made there any more.
    #[test]
    fn a_switch_says_how_two_days_go_together() {
        let t = &AutoTr::EN;
        let stored = |expr: &str, both_days: bool| {
            let mut f = JobForm::new();
            f.load_schedule(&CronScheduleSpec { kind: "cron".into(), expr: Some(expr.into()), both_days, ..Default::default() });
            f
        };
        // What the job means stays, also with another time and other days …
        for (old, both, typed) in [("0 9 1,15 * 1", true, "0 9 1,15 * 1"), ("0 9 1-7 * 1", true, "30 10 1-7 * TUE"), ("0 9 1,15 * 1", false, "0 9 1,20 * 1")] {
            let mut f = stored(old, both);
            f.expr = typed.into();
            assert_eq!(f.schedule(t).unwrap().both_days, both, "{old} -> {typed}");
        }
        // … but one with a single day never said anything about two.
        for mut f in [stored("0 9 * * 1", true), JobForm::new()] {
            (f.kind, f.expr) = (Kind::Cron, "0 9 1,15 * 1".into());
            assert!(!f.schedule(t).unwrap().both_days);
        }

        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        style::install(&ctx);
        // Where the switch is drawn, if it is.
        let frame = |f: &mut JobForm, events: Vec<egui::Event>| -> Option<egui::Pos2> {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 700.0));
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let mut drawn = ctx.run_ui(input, |ui| f.ui(ui, t, &[]));
            drawn.textures_delta.clear();
            let mut found = Vec::new();
            drawn.shapes.iter().for_each(|s| texts(&s.shape, &mut found));
            found.into_iter().find(|(text, _)| text == t.both_days).map(|(_, at)| at)
        };
        let mut f = stored("0 9 1,15 * 1", true);
        for (typed, shown) in [
            ("0 9 1 * *", false),
            ("30 8 * * 1-5", false),
            ("0 9 */2 * 1", false),
            ("0 9 1,15 *", false),
            ("0 0 9 1-7 * MON", true),
            ("0 9 1,15 * 1", true),
        ] {
            f.expr = typed.into();
            frame(&mut f, vec![]);
            assert_eq!(frame(&mut f, vec![]).is_some(), shown, "{typed}");
        }
        for both in [false, true] {
            let at = frame(&mut f, vec![]).unwrap();
            let press = |pressed: bool| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
            for event in [egui::Event::PointerMoved(at), press(true), press(false)] {
                frame(&mut f, vec![event]);
            }
            assert_eq!(f.schedule(t).unwrap().both_days, both);
        }
    }
}
