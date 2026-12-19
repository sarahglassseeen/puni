//! The Usage page (main area, opened from the sidebar): token use and model
//! requests of the last 7 or 30 days from the `rs_usage` table: overview
//! cards, a stacked daily bar chart, a per-model table and a per-source split.
//! Dates are UTC days, like `DbStore::record_usage` writes them.

use chrono::{Duration as Days, NaiveDate, Utc};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use punibot_core::db::UsageRow;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::i18n::Lang;
use crate::style::{self, Palette};

crate::tr_table! {
    pub struct UsageTr ("usage") {
        title: "Thống kê sử dụng", "Usage";
        subtitle: "Token và yêu cầu gửi tới model trong {n} ngày qua (theo ngày UTC).", "Tokens and model requests over the last {n} days (UTC days).";
        days7: "7 ngày", "7 days";
        days30: "30 ngày", "30 days";
        total_tokens: "Tổng token", "Total tokens";
        in_out: "{in} vào · {out} ra", "{in} in · {out} out";
        requests: "Yêu cầu", "Requests";
        per_day: "~{n} mỗi ngày", "~{n} per day";
        failed: "Yêu cầu lỗi", "Failed requests";
        of_requests: "{p} số yêu cầu", "{p} of requests";
        cache_hit: "Tỉ lệ dùng cache", "Cache hit";
        cache_read_n: "{n} token đọc từ cache", "{n} tokens read from cache";
        avg_time: "Thời gian TB", "Avg. time";
        avg_time_sub: "từ đầu lượt tới khi model trả lời", "from turn start to the model's reply";
        daily: "Token theo ngày", "Daily tokens";
        cache_read: "Đọc từ cache", "Cache read";
        cache_write: "Ghi cache", "Cache write";
        input: "Đầu vào (không cache)", "Input (uncached)";
        output: "Đầu ra", "Output";
        peak: "cao nhất", "peak";
        average: "TB", "avg";
        n_requests: "{n} yêu cầu", "{n} requests";
        n_failed: "{n} lỗi", "{n} failed";
        top_models: "Model", "Models";
        by_model: "Theo model", "By model";
        col_model: "Model", "Model";
        col_requests: "Yêu cầu", "Requests";
        col_tokens: "Token", "Tokens";
        col_share: "Tỉ lệ", "Share";
        col_cache: "Cache", "Cache";
        col_failed: "Lỗi", "Failed";
        col_avg: "TB/yêu cầu", "Avg/request";
        by_source: "Theo nguồn", "By source";
        src_user: "Trò chuyện", "Chat";
        src_background: "Nền (cron, trợ lý phụ, trigger, kênh…)", "Background (cron, subagents, triggers…)";
        src_cron: "Tự động hoá", "Automations";
        src_dream: "Bộ nhớ (dream)", "Memory (dream)";
        src_subagent: "Trợ lý phụ", "Subagents";
        src_heartbeat: "Heartbeat", "Heartbeat";
        src_system: "Lệnh phụ", "Auxiliary calls";
        src_title: "Đặt tên chat", "Chat titles";
        src_rules: "Kiểm tra quy tắc", "Rules checks";
        src_judge: "Chấm mục tiêu", "Goal reviews";
        src_compact: "Tóm tắt hội thoại", "Conversation summaries";
        src_api: "API", "API";
        empty: "Chưa có yêu cầu nào tới model trong {n} ngày qua.", "No model requests in the last {n} days.";
        load_error: "Không đọc được thống kê: {e}", "Cannot read usage: {e}";
    }
}

/// Sums of usage rows.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub requests: i64,
    pub failed: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub duration_ms: i64,
}

impl Totals {
    fn add(&mut self, r: &UsageRow) {
        self.requests += r.requests;
        self.failed += r.failed;
        self.input += r.input_tokens;
        self.output += r.output_tokens;
        self.cache_read += r.cache_read_tokens;
        self.cache_write += r.cache_write_tokens;
        self.duration_ms += r.duration_ms;
    }
    pub fn tokens(&self) -> i64 {
        self.input + self.output
    }
    /// Prompt tokens that were neither read from nor written to the cache.
    pub fn uncached(&self) -> i64 {
        (self.input - self.cache_read - self.cache_write).max(0)
    }
    pub fn cache_share(&self) -> Option<f64> {
        (self.input > 0).then(|| self.cache_read as f64 / self.input as f64)
    }
    pub fn avg_ms(&self) -> Option<i64> {
        (self.requests > 0).then(|| self.duration_ms / self.requests)
    }
    /// Chart segments bottom to top: cache read, cache write, uncached input, output.
    fn segments(&self) -> [i64; 4] {
        let cache_write = self.cache_write.min((self.input - self.cache_read).max(0));
        [self.cache_read.min(self.input), cache_write, self.uncached(), self.output]
    }
}

/// Usage of one range, ready to draw.
#[derive(Debug, Default)]
pub struct UsageData {
    /// One entry per day, oldest first, days without usage included.
    pub days: Vec<(NaiveDate, Totals, Vec<(String, i64)>)>,
    pub total: Totals,
    /// (provider, model, totals), most tokens first.
    pub models: Vec<(String, String, Totals)>,
    /// (source, totals), most tokens first.
    pub sources: Vec<(String, Totals)>,
}

impl UsageData {
    /// Groups `rows` into `range` days ending `today`.
    pub fn build(rows: &[UsageRow], today: NaiveDate, range: u32) -> Self {
        let start = today - Days::days(range as i64 - 1);
        let mut days: Vec<(NaiveDate, Totals, Vec<(String, i64)>)> =
            (0..range as i64).map(|i| (start + Days::days(i), Totals::default(), Vec::new())).collect();
        let mut out = UsageData::default();
        for r in rows {
            let Ok(date) = NaiveDate::parse_from_str(&r.date, "%Y-%m-%d") else { continue };
            if date < start || date > today {
                continue;
            }
            let day = &mut days[(date - start).num_days() as usize];
            day.1.add(r);
            let tokens = r.input_tokens + r.output_tokens;
            match day.2.iter_mut().find(|(m, _)| *m == r.model) {
                Some(m) => m.1 += tokens,
                None => day.2.push((r.model.clone(), tokens)),
            }
            out.total.add(r);
            match out.models.iter_mut().find(|(p, m, _)| *p == r.provider && *m == r.model) {
                Some(m) => m.2.add(r),
                None => {
                    let mut t = Totals::default();
                    t.add(r);
                    out.models.push((r.provider.clone(), r.model.clone(), t));
                }
            }
            match out.sources.iter_mut().find(|(s, _)| *s == r.source) {
                Some(s) => s.1.add(r),
                None => {
                    let mut t = Totals::default();
                    t.add(r);
                    out.sources.push((r.source.clone(), t));
                }
            }
        }
        for d in &mut days {
            d.2.sort_by(|a, b| b.1.cmp(&a.1));
        }
        out.models.sort_by(|a, b| b.2.tokens().cmp(&a.2.tokens()).then(b.2.requests.cmp(&a.2.requests)));
        out.sources.sort_by(|a, b| b.1.tokens().cmp(&a.1.tokens()).then(b.1.requests.cmp(&a.1.requests)));
        out.days = days;
        out
    }
}

// ---------- number formatting (shared with the context window) ----------

fn vi(lang: &Lang) -> bool {
    match lang {
        Lang::Vi => true,
        Lang::En => false,
        Lang::Custom(code) => crate::i18n::pack(code).base_vi(),
    }
}

/// `12,345` (English) or `12.345` (Vietnamese).
pub fn fmt_exact(lang: &Lang, n: i64) -> String {
    let sep = if vi(lang) { '.' } else { ',' };
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    if n < 0 {
        out.insert(0, '-');
    }
    out
}

/// `950`, `12.3K`, `4.5M`, `1.2B` (decimal comma in Vietnamese).
pub fn fmt_compact(lang: &Lang, n: i64) -> String {
    let a = n.unsigned_abs() as f64;
    let (v, unit) = if a >= 1e9 {
        (a / 1e9, "B")
    } else if a >= 1e6 {
        (a / 1e6, "M")
    } else if a >= 1e3 {
        (a / 1e3, "K")
    } else {
        return n.to_string();
    };
    let mut s = if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
    if s.ends_with(".0") {
        s.truncate(s.len() - 2);
    }
    if vi(lang) {
        s = s.replace('.', ",");
    }
    format!("{}{s}{unit}", if n < 0 { "-" } else { "" })
}

pub fn fmt_percent(lang: &Lang, share: f64) -> String {
    let p = share * 100.0;
    let s = if p > 0.0 && p < 0.1 {
        "<0.1".to_string()
    } else if p < 10.0 && p.fract() != 0.0 {
        format!("{p:.1}")
    } else {
        format!("{p:.0}")
    };
    let s = if vi(lang) { s.replace('.', ",") } else { s };
    format!("{s}%")
}

pub fn fmt_duration(lang: &Lang, ms: i64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        let s = format!("{:.1} s", ms as f64 / 1000.0);
        if vi(lang) { s.replace('.', ",") } else { s }
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

fn fmt_date(lang: &Lang, d: NaiveDate) -> String {
    if vi(lang) { d.format("%d/%m").to_string() } else { d.format("%b %-d").to_string() }
}

// ---------- page ----------

/// Colors of the chart segments (cache read, cache write, uncached input, output).
fn segment_colors(p: &Palette) -> [Color32; 4] {
    [p.link.gamma_multiply(0.45), p.link, p.warn.gamma_multiply(0.75), p.accent]
}

pub struct UsagePage {
    range: u32,
    data: Option<UsageData>,
    error: Option<String>,
    loaded_at: Option<Instant>,
    loaded_range: u32,
}

impl Default for UsagePage {
    fn default() -> Self {
        Self { range: 30, data: None, error: None, loaded_at: None, loaded_range: 0 }
    }
}

/// How often the page re-reads the table while it is shown.
const REFRESH: Duration = Duration::from_secs(5);

impl UsagePage {
    fn load(&mut self, state: &Arc<AppState>) {
        let today = Utc::now().date_naive();
        let since = (today - Days::days(self.range as i64 - 1)).format("%Y-%m-%d").to_string();
        let rows = state.db.lock().unwrap().usage_rows_since(&since);
        match rows {
            Ok(rows) => {
                self.data = Some(UsageData::build(&rows, today, self.range));
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
        self.loaded_at = Some(Instant::now());
        self.loaded_range = self.range;
    }

    pub fn show(&mut self, ui: &mut egui::Ui, lang: &Lang, _rt: &Runtime, state: &Arc<AppState>) {
        if self.loaded_range != self.range || self.loaded_at.is_none_or(|t| t.elapsed() > REFRESH) {
            self.load(state);
        }
        ui.ctx().request_repaint_after(REFRESH);
        let t = UsageTr::get(lang);
        let p = *style::palette(ui);

        egui::ScrollArea::vertical().id_salt("usage-page").auto_shrink([false, false]).show(ui, |ui| {
            let width = (ui.available_width() - 16.0).min(880.0);
            // One centred column of exactly `width` (a `vertical_centered` child
            // reported the whole window as its width once the cards were in).
            let pad = ((ui.available_width() - width) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(pad);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    ui.add_space(6.0);
                    self.header(ui, t, &p);
                    if let Some(e) = &self.error {
                        ui.label(RichText::new(t.load_error.replace("{e}", e)).color(p.danger));
                        return;
                    }
                    let Some(data) = &self.data else { return };
                    if data.total.requests == 0 {
                        style::empty_state(ui, crate::icons::Icon::CHART, &t.empty.replace("{n}", &self.range.to_string()));
                        return;
                    }
                    overview(ui, t, lang, &p, data, self.range);
                    ui.add_space(14.0);
                    card(ui, &p, |ui| daily_chart(ui, t, lang, &p, data));
                    ui.add_space(14.0);
                    card(ui, &p, |ui| model_table(ui, t, lang, &p, data));
                    ui.add_space(14.0);
                    card(ui, &p, |ui| source_split(ui, t, lang, &p, data));
                    ui.add_space(20.0);
                });
            });
        });
    }

    fn header(&mut self, ui: &mut egui::Ui, t: &UsageTr, _p: &Palette) {
        let sub = t.subtitle.replace("{n}", &self.range.to_string());
        let mut chosen = None;
        style::page_header(ui, crate::icons::Icon::CHART, t.title, Some(&sub), |ui| {
            let ranges = [7, 30];
            let current = ranges.iter().position(|n| *n == self.range).unwrap_or(1);
            if let Some(i) = style::segmented(ui, "usage-range", &[t.days7, t.days30], current) {
                chosen = Some(ranges[i]);
            }
        });
        if let Some(r) = chosen {
            self.range = r;
        }
    }
}

fn card(ui: &mut egui::Ui, p: &Palette, add: impl FnOnce(&mut egui::Ui)) {
    let dark = ui.visuals().dark_mode;
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(10)
        .shadow(if dark { egui::Shadow::NONE } else { egui::Shadow { offset: [0, 2], blur: 8, spread: 0, color: p.shadow } })
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).family(crate::style::sb()).size(15.0));
    ui.add_space(6.0);
}

fn overview(ui: &mut egui::Ui, t: &UsageTr, lang: &Lang, p: &Palette, data: &UsageData, range: u32) {
    use crate::icons::Icon;
    let tot = &data.total;
    let cards: [(Icon, Color32, &str, String, String, String); 5] = [
        (
            Icon::CPU,
            p.accent,
            t.total_tokens,
            fmt_compact(lang, tot.tokens()),
            t.in_out.replace("{in}", &fmt_compact(lang, tot.input)).replace("{out}", &fmt_compact(lang, tot.output)),
            fmt_exact(lang, tot.tokens()),
        ),
        (
            Icon::ACTIVITY,
            p.link,
            t.requests,
            fmt_exact(lang, tot.requests),
            t.per_day.replace("{n}", &fmt_exact(lang, (tot.requests as f64 / range as f64).round() as i64)),
            String::new(),
        ),
        (
            Icon::ALERT,
            if tot.failed > 0 { p.danger } else { p.muted_fg },
            t.failed,
            fmt_exact(lang, tot.failed),
            t.of_requests.replace("{p}", &fmt_percent(lang, tot.failed as f64 / tot.requests.max(1) as f64)),
            String::new(),
        ),
        (
            Icon::DATABASE,
            p.ok,
            t.cache_hit,
            tot.cache_share().map(|s| fmt_percent(lang, s)).unwrap_or_else(|| "—".into()),
            t.cache_read_n.replace("{n}", &fmt_compact(lang, tot.cache_read)),
            fmt_exact(lang, tot.cache_read),
        ),
        (
            Icon::CLOCK,
            p.warn,
            t.avg_time,
            tot.avg_ms().map(|ms| fmt_duration(lang, ms)).unwrap_or_else(|| "—".into()),
            t.avg_time_sub.to_string(),
            String::new(),
        ),
    ];
    let gap = 10.0;
    let avail = ui.available_width();
    let per_row = (((avail + gap) / (164.0 + gap)).floor() as usize).clamp(1, cards.len());
    let w = (avail - gap * (per_row as f32 - 1.0)) / per_row as f32;
    for row in cards.chunks(per_row) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (icon, tint, label, value, sub, exact) in row {
                let tip = (!exact.is_empty()).then_some(exact.as_str());
                style::kpi_card(ui, w, *icon, label, value, sub, *tint, tip);
            }
        });
        ui.add_space(gap - ui.spacing().item_spacing.y);
    }
}

fn legend(ui: &mut egui::Ui, items: &[(Color32, &str)]) {
    ui.horizontal_wrapped(|ui| {
        for (color, label) in items {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            ui.painter().rect_filled(r, 2.0, *color);
            ui.label(RichText::new(*label).size(12.0));
            ui.add_space(8.0);
        }
    });
}

fn daily_chart(ui: &mut egui::Ui, t: &UsageTr, lang: &Lang, p: &Palette, data: &UsageData) {
    section_title(ui, t.daily);
    let colors = segment_colors(p);
    let labels = [t.cache_read, t.cache_write, t.input, t.output];

    let axis_w = 64.0;
    let height = 190.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height + 22.0), Sense::hover());
    let plot = Rect::from_min_max(Pos2::new(rect.left() + axis_w, rect.top() + 8.0), Pos2::new(rect.right(), rect.top() + 8.0 + height - 8.0));
    let painter = ui.painter_at(rect.expand(2.0));
    let small = FontId::proportional(11.0);

    let values: Vec<i64> = data.days.iter().map(|d| d.1.tokens()).collect();
    let peak = values.iter().copied().max().unwrap_or(0).max(1);
    let average = values.iter().sum::<i64>() as f64 / values.len().max(1) as f64;
    let y_of = |v: f64| plot.bottom() - (v / peak as f64) as f32 * plot.height();

    // Axis: peak at the top, average as a dashed reference line, zero at the bottom.
    let grid = Stroke::new(1.0, p.border);
    painter.hline(plot.x_range(), plot.top(), grid);
    painter.text(Pos2::new(plot.left() - 8.0, plot.top()), Align2::RIGHT_CENTER, fmt_compact(lang, peak), small.clone(), p.muted_fg);
    let avg_y = y_of(average);
    if avg_y - plot.top() > 14.0 && plot.bottom() - avg_y > 10.0 {
        painter.extend(egui::Shape::dashed_line(&[Pos2::new(plot.left(), avg_y), Pos2::new(plot.right(), avg_y)], Stroke::new(1.0, p.muted_fg.gamma_multiply(0.6)), 4.0, 4.0));
        painter.text(
            Pos2::new(plot.left() - 8.0, avg_y),
            Align2::RIGHT_CENTER,
            format!("{} {}", t.average, fmt_compact(lang, average.round() as i64)),
            small.clone(),
            p.muted_fg,
        );
    }
    painter.hline(plot.x_range(), plot.bottom(), Stroke::new(1.0, p.muted_fg.gamma_multiply(0.5)));

    // Bars.
    let n = data.days.len().max(1);
    let col_w = plot.width() / n as f32;
    let gap = (col_w * 0.22).clamp(1.0, 6.0).max(col_w - 44.0);
    let hovered = resp.hover_pos().filter(|pos| plot.x_range().contains(pos.x)).map(|pos| (((pos.x - plot.left()) / col_w) as usize).min(n - 1));
    for (i, (_, totals, _)) in data.days.iter().enumerate() {
        let x0 = plot.left() + i as f32 * col_w + gap / 2.0;
        let x1 = x0 + col_w - gap;
        if hovered == Some(i) {
            let pad = (gap / 2.0).min(6.0);
            painter.rect_filled(Rect::from_min_max(Pos2::new(x0 - pad, plot.top()), Pos2::new(x1 + pad, plot.bottom())), 4.0, p.sidebar_hover);
        }
        let mut acc = 0i64;
        for (seg, value) in totals.segments().iter().enumerate() {
            if *value <= 0 {
                continue;
            }
            let (y_bottom, y_top) = (y_of(acc as f64), y_of((acc + value) as f64));
            acc += value;
            let r = Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, y_bottom));
            // Round only the top of the bar.
            let top = acc == totals.tokens();
            let radius = if top { egui::CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 } } else { egui::CornerRadius::ZERO };
            painter.rect_filled(r, radius, colors[seg]);
        }
    }

    // Date axis: first day, last day and the peak day.
    let date_y = plot.bottom() + 6.0;
    let peak_idx = values.iter().position(|v| *v == peak);
    let first = data.days.first().map(|d| d.0);
    let last = data.days.last().map(|d| d.0);
    if let (Some(first), Some(last)) = (first, last) {
        painter.text(Pos2::new(plot.left(), date_y), Align2::LEFT_TOP, fmt_date(lang, first), small.clone(), p.muted_fg);
        painter.text(Pos2::new(plot.right(), date_y), Align2::RIGHT_TOP, fmt_date(lang, last), small.clone(), p.muted_fg);
        if let Some(i) = peak_idx {
            let cx = plot.left() + (i as f32 + 0.5) * col_w;
            if cx - plot.left() > 60.0 && plot.right() - cx > 60.0 {
                let label = format!("{} · {}", fmt_date(lang, data.days[i].0), t.peak);
                painter.text(Pos2::new(cx, date_y), Align2::CENTER_TOP, label, small.clone(), p.warn);
            }
        }
    }

    // Tooltip for the hovered day.
    if let (Some(i), Some(pos)) = (hovered, resp.hover_pos()) {
        let (date, totals, models) = &data.days[i];
        if totals.requests > 0 {
            let right_half = pos.x > rect.center().x;
            egui::Area::new(egui::Id::unique("usage-chart-tip"))
                .order(egui::Order::Tooltip)
                .interactable(false)
                .fixed_pos(pos + egui::vec2(if right_half { -14.0 } else { 14.0 }, 12.0))
                .pivot(if right_half { Align2::RIGHT_TOP } else { Align2::LEFT_TOP })
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        day_tooltip(ui, t, lang, p, *date, totals, models, &colors, &labels);
                    });
                });
        }
    }

    ui.add_space(4.0);
    legend(ui, &[(colors[0], labels[0]), (colors[1], labels[1]), (colors[2], labels[2]), (colors[3], labels[3])]);
}

/// Width of the chart tooltip.
const TIP_WIDTH: f32 = 240.0;

/// One tooltip line: optional swatch, key on the left, value on the right.
fn kv(ui: &mut egui::Ui, swatch: Option<Color32>, key: &str, value: &str, p: &Palette, strong: bool) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(TIP_WIDTH, 18.0), Sense::hover());
    let painter = ui.painter();
    let mut x = r.left();
    if let Some(c) = swatch {
        painter.rect_filled(Rect::from_center_size(Pos2::new(x + 4.5, r.center().y), Vec2::splat(9.0)), 2.0, c);
        x += 16.0;
    }
    let (size, key_color) = if strong { (13.5, p.fg) } else { (12.5, p.muted_fg) };
    painter.text(Pos2::new(x, r.center().y), Align2::LEFT_CENTER, key, FontId::proportional(size), key_color);
    painter.text(Pos2::new(r.right(), r.center().y), Align2::RIGHT_CENTER, value, FontId::proportional(size), p.fg);
}

#[allow(clippy::too_many_arguments)]
fn day_tooltip(
    ui: &mut egui::Ui,
    t: &UsageTr,
    lang: &Lang,
    p: &Palette,
    date: NaiveDate,
    totals: &Totals,
    models: &[(String, i64)],
    colors: &[Color32; 4],
    labels: &[&str; 4],
) {
    ui.set_max_width(TIP_WIDTH);
    ui.spacing_mut().item_spacing.y = 2.0;
    kv(ui, None, &date.format("%Y-%m-%d").to_string(), &fmt_exact(lang, totals.tokens()), p, true);
    ui.add_space(2.0);
    for (i, v) in totals.segments().iter().enumerate() {
        if i == 1 && *v == 0 {
            continue;
        }
        kv(ui, Some(colors[i]), labels[i], &fmt_exact(lang, *v), p, false);
    }
    ui.separator();
    kv(ui, None, t.cache_hit, &totals.cache_share().map(|s| fmt_percent(lang, s)).unwrap_or_else(|| "—".into()), p, false);
    let mut req = t.n_requests.replace("{n}", &fmt_exact(lang, totals.requests));
    if totals.failed > 0 {
        req.push_str(&format!(" · {}", t.n_failed.replace("{n}", &fmt_exact(lang, totals.failed))));
    }
    kv(ui, None, t.requests, &req, p, false);
    if let Some(ms) = totals.avg_ms() {
        kv(ui, None, t.avg_time, &fmt_duration(lang, ms), p, false);
    }
    if !models.is_empty() {
        ui.separator();
        ui.label(RichText::new(t.top_models).size(12.0).family(crate::style::sb()).color(p.muted_fg));
        for (m, tokens) in models.iter().take(4) {
            kv(ui, None, m, &fmt_compact(lang, *tokens), p, false);
        }
    }
}

/// A thin horizontal share bar.
fn share_bar(ui: &mut egui::Ui, width: f32, share: f64, color: Color32, p: &Palette) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(width, 6.0), Sense::hover());
    ui.painter().rect_filled(r, 3.0, p.secondary);
    let w = (r.width() * share.clamp(0.0, 1.0) as f32).max(if share > 0.0 { 2.0 } else { 0.0 });
    ui.painter().rect_filled(Rect::from_min_size(r.min, egui::vec2(w, r.height())), 3.0, color);
}

fn model_table(ui: &mut egui::Ui, t: &UsageTr, lang: &Lang, p: &Palette, data: &UsageData) {
    section_title(ui, t.by_model);
    let total = data.total.tokens().max(1) as f64;
    let head = |ui: &mut egui::Ui, s: &str| {
        ui.label(RichText::new(s).size(12.0).color(p.muted_fg));
    };
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
    egui::Grid::new("usage-models").num_columns(7).spacing([18.0, 8.0]).min_col_width(40.0).show(ui, |ui| {
        head(ui, t.col_model);
        head(ui, t.col_requests);
        head(ui, t.col_tokens);
        head(ui, t.col_share);
        head(ui, t.col_cache);
        head(ui, t.col_failed);
        head(ui, t.col_avg);
        ui.end_row();
        for (provider, model, tot) in &data.models {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new(model).family(crate::style::sb()));
                ui.label(RichText::new(provider).size(11.5).color(p.muted_fg));
            });
            ui.label(fmt_exact(lang, tot.requests));
            ui.label(fmt_compact(lang, tot.tokens())).on_hover_text(
                t.in_out.replace("{in}", &fmt_exact(lang, tot.input)).replace("{out}", &fmt_exact(lang, tot.output)),
            );
            ui.horizontal(|ui| {
                let share = tot.tokens() as f64 / total;
                share_bar(ui, 90.0, share, p.accent, p);
                ui.label(RichText::new(fmt_percent(lang, share)).size(12.5));
            });
            ui.label(tot.cache_share().map(|s| fmt_percent(lang, s)).unwrap_or_else(|| "—".into()));
            ui.label(RichText::new(fmt_exact(lang, tot.failed)).color(if tot.failed > 0 { p.danger } else { p.fg }));
            ui.label(tot.avg_ms().map(|ms| fmt_duration(lang, ms)).unwrap_or_else(|| "—".into()));
            ui.end_row();
        }
    });
}

fn source_label(t: &UsageTr, source: &str) -> String {
    match source {
        "user" | "chat" => t.src_user,
        "background" => t.src_background,
        "cron" => t.src_cron,
        "dream" | "memory" => t.src_dream,
        "subagent" => t.src_subagent,
        "heartbeat" => t.src_heartbeat,
        "system" => t.src_system,
        "title" => t.src_title,
        "rules" => t.src_rules,
        "judge" => t.src_judge,
        "compact" => t.src_compact,
        "api" => t.src_api,
        other => return other.to_string(),
    }
    .to_string()
}

fn source_split(ui: &mut egui::Ui, t: &UsageTr, lang: &Lang, p: &Palette, data: &UsageData) {
    section_title(ui, t.by_source);
    let palette = [p.accent, p.link, p.ok, p.warn, p.danger, p.muted_fg];
    let total = data.total.tokens().max(1) as f64;

    // One stacked bar with every source.
    let (bar, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 12.0), Sense::hover());
    ui.painter().rect_filled(bar, 6.0, p.secondary);
    let mut x = bar.left();
    let mut hovered: Option<usize> = None;
    for (i, (_, tot)) in data.sources.iter().enumerate() {
        let w = (tot.tokens() as f64 / total) as f32 * bar.width();
        if w <= 0.0 {
            continue;
        }
        let r = Rect::from_min_max(Pos2::new(x, bar.top()), Pos2::new((x + w).min(bar.right()), bar.bottom()));
        let first = i == 0;
        let last = x + w >= bar.right() - 0.5;
        let radius = egui::CornerRadius {
            nw: if first { 6 } else { 0 },
            sw: if first { 6 } else { 0 },
            ne: if last { 6 } else { 0 },
            se: if last { 6 } else { 0 },
        };
        ui.painter().rect_filled(r, radius, palette[i % palette.len()]);
        if resp.hover_pos().is_some_and(|pos| r.x_range().contains(pos.x)) {
            hovered = Some(i);
        }
        x += w;
    }
    if let Some(i) = hovered {
        let (src, tot) = &data.sources[i];
        resp.on_hover_text_at_pointer(format!("{}: {} ({})", source_label(t, src), fmt_exact(lang, tot.tokens()), fmt_percent(lang, tot.tokens() as f64 / total)));
    }
    ui.add_space(8.0);

    egui::Grid::new("usage-sources").num_columns(4).spacing([18.0, 6.0]).show(ui, |ui| {
        for (i, (src, tot)) in data.sources.iter().enumerate() {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                ui.painter().rect_filled(r, 2.0, palette[i % palette.len()]);
                ui.label(source_label(t, src)).on_hover_text(src);
            });
            ui.label(RichText::new(fmt_percent(lang, tot.tokens() as f64 / total)).family(crate::style::sb()));
            ui.label(RichText::new(fmt_compact(lang, tot.tokens())).color(p.muted_fg)).on_hover_text(fmt_exact(lang, tot.tokens()));
            ui.label(RichText::new(t.n_requests.replace("{n}", &fmt_exact(lang, tot.requests))).color(p.muted_fg));
            ui.end_row();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(date: &str, model: &str, source: &str, input: i64, output: i64, cache: i64, failed: i64) -> UsageRow {
        UsageRow {
            date: date.into(),
            provider: "p".into(),
            model: model.into(),
            source: source.into(),
            requests: 1,
            failed,
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache,
            cache_write_tokens: 0,
            duration_ms: 1000,
        }
    }

    #[test]
    fn build_fills_every_day_and_groups() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let rows = [
            row("2026-11-20", "a", "user", 100, 10, 50, 0),
            row("2026-12-04", "a", "user", 200, 20, 0, 0),
            row("2026-12-04", "b", "background", 1000, 5, 0, 1),
            row("2026-10-01", "a", "user", 9, 9, 0, 0), // before the range
        ];
        let d = UsageData::build(&rows, today, 30);
        assert_eq!(d.days.len(), 30);
        assert_eq!(d.days.last().unwrap().0, today);
        assert_eq!(d.days.last().unwrap().1.tokens(), 1225);
        assert_eq!(d.days.last().unwrap().2[0].0, "b");
        assert_eq!(d.total.requests, 3);
        assert_eq!(d.total.failed, 1);
        assert_eq!(d.models[0].1, "b");
        assert_eq!(d.sources[0].0, "background");
        assert_eq!(d.total.cache_share(), Some(50.0 / 1300.0));
        let short = UsageData::build(&rows, today, 7);
        assert_eq!(short.total.requests, 2);
    }

    #[test]
    fn numbers() {
        assert_eq!(fmt_exact(&Lang::En, 1234567), "1,234,567");
        assert_eq!(fmt_exact(&Lang::Vi, 1234), "1.234");
        assert_eq!(fmt_compact(&Lang::En, 950), "950");
        assert_eq!(fmt_compact(&Lang::En, 12_345), "12.3K");
        assert_eq!(fmt_compact(&Lang::Vi, 4_500_000), "4,5M");
        assert_eq!(fmt_compact(&Lang::En, 2_000_000), "2M");
        assert_eq!(fmt_percent(&Lang::En, 0.0004), "<0.1%");
        assert_eq!(fmt_percent(&Lang::En, 0.5), "50%");
        assert_eq!(fmt_duration(&Lang::En, 2300), "2.3 s");
    }
}
