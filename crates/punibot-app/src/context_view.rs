#![allow(dead_code)] // Until the chat header opens the window.
//! The context inspector: a window that shows how the next model request of a
//! chat fills the context window (system prompt and its parts, tool schemas,
//! archived summary, history), with the token estimates the turn itself uses,
//! plus the real usage of the last request when it is known.
//!
//! The report is built on the runtime (`punibot_core::context_report`) and
//! kept in egui temp memory; it refreshes while the window is open.

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use punibot_core::context_report::{context_report, ContextReport, PartKind};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Lang;
use crate::style::{self, Palette};
use crate::usage_page::{fmt_compact, fmt_duration, fmt_exact, fmt_percent};

crate::tr_table! {
    pub struct ContextTr ("context") {
        title: "Ngữ cảnh", "Context";
        next_request: "Yêu cầu tiếp theo của chat này dùng khoảng", "The next request in this chat uses about";
        of_window: "trên {window} token của cửa sổ ngữ cảnh", "of the {window}-token context window";
        budget_line: "Ngân sách đầu vào {budget} token: cửa sổ trừ {reserve} dành cho câu trả lời.", "Input budget {budget} tokens: the window minus {reserve} kept for the reply.";
        system: "Lời nhắc hệ thống", "System prompt";
        tools: "Mô tả công cụ", "Tool schemas";
        archive: "Tóm tắt đã lưu trữ", "Archived summary";
        history: "Lịch sử", "History";
        free: "Còn trống", "Free";
        reserved: "Dành cho câu trả lời", "Reserved for the reply";
        part_identity: "Danh tính và môi trường", "Identity and runtime";
        part_instructions: "Tệp hướng dẫn", "Instruction files";
        part_tool_notes: "Ghi chú dùng công cụ", "Tool usage notes";
        part_memory: "Bộ nhớ (MEMORY.md)", "Memory (MEMORY.md)";
        part_active_skills: "Skill luôn bật", "Always-on skills";
        part_skills: "Danh sách skill", "Skill list";
        part_goal: "Mục tiêu", "Goal";
        part_rules: "Quy tắc của bạn", "Your rules";
        n_messages: "{n} tin nhắn", "{n} messages";
        n_tools: "{n} công cụ", "{n} tools";
        n_skills: "{n} skill", "{n} skills";
        role_user: "Người dùng", "User";
        role_assistant: "Trợ lý", "Assistant";
        role_tool: "Kết quả công cụ", "Tool results";
        archived_note: "Thay cho {n} tin nhắn cũ, gửi ở đầu cuộc trò chuyện, sau lời nhắc hệ thống.", "Replaces {n} older messages; sent at the head of the conversation, behind the system prompt.";
        no_archive: "Chưa nén lần nào.", "Not compacted yet.";
        no_history: "Chưa có tin nhắn.", "No messages yet.";
        mcp_note: "Công cụ MCP được gọi qua tool_search nên không nằm ở đây.", "MCP tools are reached through tool_search, so they are not listed here.";
        show_all: "Xem tất cả ({n})", "Show all ({n})";
        show_less: "Thu gọn", "Show less";
        over_budget: "Vượt ngân sách: lượt tới sẽ nén lịch sử cũ trước khi gọi model.", "Over budget: the next turn compacts older history before calling the model.";
        trimmed: "Nếu vẫn không đủ chỗ, {n} tin nhắn cũ nhất sẽ bị bỏ khỏi yêu cầu.", "If that is not enough, the {n} oldest messages are left out of the request.";
        last_request: "Yêu cầu gần nhất", "Last request";
        last_request_sub: "Số thật do nhà cung cấp trả về", "Real numbers reported by the provider";
        no_last_request: "Chưa có yêu cầu nào được ghi lại cho chat này.", "No request recorded for this chat yet.";
        input: "Đầu vào", "Input";
        output: "Đầu ra", "Output";
        cached: "Đọc từ cache", "Cache read";
        cache_write: "Ghi cache", "Cache write";
        window_used: "Đã dùng cửa sổ", "Window used";
        ago: "{t} trước", "{t} ago";
        estimate_note: "Số token là ước lượng (khoảng 4 ký tự một token), cùng cách PUNI dùng để quyết định khi nào nén.", "Token counts are estimates (about 4 characters per token), the same ones PUNI uses to decide when to compact.";
        loading: "Đang tính…", "Calculating…";
        refresh: "Làm mới", "Refresh";
        temporary: "Chat tạm", "Temporary chat";
    }
}

/// How often an open window rebuilds its report.
const REFRESH: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Slot {
    key: String,
    report: Option<ContextReport>,
    loading: bool,
    fetched_at: Option<Instant>,
}

type Shared = Arc<Mutex<Slot>>;

fn slot(ctx: &egui::Context) -> Shared {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Shared>(egui::Id::unique("context-view-slot")).clone())
}

fn request(ctx: &egui::Context, rt: &Runtime, state: &Arc<AppState>, shared: &Shared, key: &str) {
    {
        let mut s = shared.lock().unwrap();
        if s.loading {
            return;
        }
        s.loading = true;
        if s.key != key {
            s.key = key.to_string();
            s.report = None;
        }
    }
    let (st, sh, k, ctx) = (state.clone(), shared.clone(), key.to_string(), ctx.clone());
    rt.spawn(async move {
        let report = context_report(&st, &k).await;
        let mut s = sh.lock().unwrap();
        if s.key == k {
            s.report = Some(report);
            s.fetched_at = Some(Instant::now());
        }
        s.loading = false;
        drop(s);
        ctx.request_repaint();
    });
}

/// Draws the context window for `session_key` while `open` is true.
pub fn show_context_window(ctx: &egui::Context, open: &mut bool, lang: &Lang, rt: &Runtime, state: &Arc<AppState>, session_key: &str) {
    let shared = slot(ctx);
    if !*open {
        // Reopening shows fresh numbers.
        shared.lock().unwrap().fetched_at = None;
        return;
    }
    let stale = {
        let s = shared.lock().unwrap();
        s.key != session_key || s.fetched_at.is_none_or(|t| t.elapsed() > REFRESH)
    };
    if stale {
        request(ctx, rt, state, &shared, session_key);
    }
    ctx.request_repaint_after(REFRESH);

    let t = ContextTr::get(lang);
    let mut refresh = false;
    let mut close = false;
    egui::Window::new(t.title)
        .id(egui::Id::unique("context-view-window"))
        .frame(style::dialog_frame(&ctx.global_style()))
        // Its own header (title and close button) instead of egui's bar, and
        // it opens under the context ring at the top right of the chat.
        .title_bar(false)
        .collapsible(false)
        .resizable(true)
        .default_width(460.0)
        .min_width(360.0)
        .default_height(620.0)
        .pivot(egui::Align2::RIGHT_TOP)
        .default_pos(egui::pos2(ctx.content_rect().right() - 16.0, ctx.content_rect().top() + 58.0))
        .show(ctx, |ui| {
            let p = *style::palette(ui);
            ui.horizontal(|ui| {
                ui.label(style::strong(t.title, 17.0).color(p.fg));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::icon_button(ui, crate::icons::Icon::X, "").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(8.0);
            let s = shared.lock().unwrap();
            match s.report.as_ref().filter(|r| r.session_key == session_key) {
                None => {
                    ui.horizontal(|ui| {
                        crate::style::spinner(ui, 14.0);
                        ui.label(RichText::new(t.loading).color(p.muted_fg));
                    });
                }
                Some(r) => {
                    egui::ScrollArea::vertical().id_salt("context-view-scroll").auto_shrink([false, true]).show(ui, |ui| {
                        refresh = body(ui, t, lang, &p, r, s.loading);
                    });
                }
            }
        });
    if close {
        *open = false;
    }
    if refresh {
        shared.lock().unwrap().fetched_at = None;
    }
}

/// Top-level sections of the window, in drawing order.
#[derive(Clone, Copy, PartialEq)]
enum Section {
    System,
    Tools,
    Archive,
    History,
}

fn section_color(p: &Palette, s: Section) -> Color32 {
    match s {
        Section::System => p.accent,
        Section::Tools => p.ok,
        Section::Archive => p.warn,
        Section::History => p.muted_fg,
    }
}

fn part_label(t: &ContextTr, k: PartKind) -> &'static str {
    match k {
        PartKind::Identity => t.part_identity,
        PartKind::Instructions => t.part_instructions,
        PartKind::ToolNotes => t.part_tool_notes,
        PartKind::Memory => t.part_memory,
        PartKind::ActiveSkills => t.part_active_skills,
        PartKind::Skills => t.part_skills,
        PartKind::Goal => t.part_goal,
        PartKind::Rules => t.part_rules,
    }
}

fn share_of(r: &ContextReport, tokens: usize) -> f64 {
    tokens as f64 / r.context_window.max(1) as f64
}

/// Returns true when the user asked for a refresh.
fn body(ui: &mut egui::Ui, t: &ContextTr, lang: &Lang, p: &Palette, r: &ContextReport, loading: bool) -> bool {
    let mut refresh = false;
    let tok = |n: usize| fmt_exact(lang, n as i64);

    // Summary line.
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{} · {}", r.model, r.provider)).size(12.5).color(p.muted_fg));
        if r.temporary {
            ui.label(RichText::new(t.temporary).size(12.0).color(p.warn));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if loading {
                crate::style::spinner(ui, 14.0);
            } else if style::icon_button(ui, crate::icons::Icon::REFRESH, t.refresh).clicked() {
                refresh = true;
            }
        });
    });
    ui.label(RichText::new(t.next_request).color(p.muted_fg));
    ui.horizontal(|ui| {
        let used = r.used_share();
        let color = if r.over_budget { p.danger } else if used > 0.75 { p.warn } else { p.fg };
        ui.label(RichText::new(format!("≈{}", fmt_compact(lang, r.total_tokens as i64))).size(26.0).family(crate::style::sb()).color(color))
            .on_hover_text(tok(r.total_tokens));
        ui.label(RichText::new(format!("({})", fmt_percent(lang, used as f64))).size(16.0).color(color));
    });
    ui.label(RichText::new(t.of_window.replace("{window}", &fmt_exact(lang, r.context_window as i64))).size(12.5).color(p.muted_fg));
    ui.add_space(8.0);

    window_bar(ui, t, lang, p, r);
    ui.add_space(4.0);
    let reserve = r.context_window.saturating_sub(r.input_budget);
    ui.label(
        RichText::new(t.budget_line.replace("{budget}", &tok(r.input_budget)).replace("{reserve}", &tok(reserve)))
            .size(12.0)
            .color(p.muted_fg),
    );
    if r.over_budget {
        ui.add_space(4.0);
        ui.label(RichText::new(t.over_budget).color(p.danger));
        if r.trimmed_messages > 0 {
            ui.label(RichText::new(t.trimmed.replace("{n}", &r.trimmed_messages.to_string())).size(12.5).color(p.danger));
        }
    }
    ui.add_space(10.0);

    // System prompt and its parts.
    if section_row(ui, "sys", section_color(p, Section::System), t.system, r.system_tokens, share_of(r, r.system_tokens), lang, p, true) {
        for part in &r.prompt_parts {
            let mut detail = String::new();
            if matches!(part.kind, PartKind::Skills | PartKind::ActiveSkills) && !part.items.is_empty() {
                detail = t.n_skills.replace("{n}", &part.items.len().to_string());
            }
            let expandable = !part.items.is_empty();
            let id = ("sys-part", part.kind as u8);
            if sub_row(ui, id, part_label(t, part.kind), &detail, part.tokens, lang, p, expandable) {
                item_list(ui, t, lang, p, id, &part.items, 8);
            }
        }
    }
    // Tool schemas.
    if section_row(ui, "tools", section_color(p, Section::Tools), t.tools, r.tools_tokens, share_of(r, r.tools_tokens), lang, p, !r.tools.is_empty()) {
        note(ui, &t.n_tools.replace("{n}", &r.tools.len().to_string()), p);
        item_list(ui, t, lang, p, ("tools", 0), &r.tools, 10);
        note(ui, t.mcp_note, p);
    }
    // Archived summary.
    if section_row(ui, "archive", section_color(p, Section::Archive), t.archive, r.archive_tokens, share_of(r, r.archive_tokens), lang, p, true) {
        let text = if r.archive_tokens > 0 { t.archived_note.replace("{n}", &r.archived_messages.to_string()) } else { t.no_archive.to_string() };
        note(ui, &text, p);
    }
    // History.
    if section_row(ui, "history", section_color(p, Section::History), t.history, r.history_tokens, share_of(r, r.history_tokens), lang, p, true) {
        if r.history_roles.is_empty() {
            note(ui, t.no_history, p);
        }
        for h in &r.history_roles {
            let label = match h.role.as_str() {
                "user" => t.role_user,
                "assistant" => t.role_assistant,
                "tool" => t.role_tool,
                other => other,
            };
            sub_row(ui, ("hist", h.role.as_str()), label, &t.n_messages.replace("{n}", &h.messages.to_string()), h.tokens, lang, p, false);
        }
    }

    ui.add_space(10.0);
    ui.separator();
    last_request(ui, t, lang, p, r);
    ui.add_space(8.0);
    ui.label(RichText::new(t.estimate_note).size(11.5).color(p.muted_fg));
    refresh
}

/// One bar for the whole window: the request's parts, free space and the reply reserve.
fn window_bar(ui: &mut egui::Ui, t: &ContextTr, lang: &Lang, p: &Palette, r: &ContextReport) {
    let (bar, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 14.0), Sense::hover());
    let painter = ui.painter_at(bar);
    let window = r.context_window.max(1) as f32;
    painter.rect_filled(bar, 7.0, p.secondary);

    // Reply reserve at the right end, drawn as a hatched area.
    let reserve = r.context_window.saturating_sub(r.input_budget) as f32;
    let reserve_x = bar.right() - bar.width() * (reserve / window).min(1.0);
    let hatch = Stroke::new(1.0, p.border);
    let mut x = reserve_x - bar.height();
    while x < bar.right() {
        painter.line_segment([Pos2::new(x, bar.bottom()), Pos2::new(x + bar.height(), bar.top())], hatch);
        x += 5.0;
    }
    painter.vline(reserve_x, bar.y_range(), Stroke::new(1.0, p.muted_fg.gamma_multiply(0.6)));

    let parts = [
        (Section::System, t.system, r.system_tokens),
        (Section::Archive, t.archive, r.archive_tokens),
        (Section::Tools, t.tools, r.tools_tokens),
        (Section::History, t.history, r.history_tokens),
    ];
    let mut x = bar.left();
    let mut hover: Option<(String, usize)> = None;
    let pointer = resp.hover_pos();
    for (s, label, tokens) in parts {
        if tokens == 0 {
            continue;
        }
        let w = (tokens as f32 / window * bar.width()).max(2.0);
        let seg = Rect::from_min_max(Pos2::new(x, bar.top()), Pos2::new((x + w).min(bar.right()), bar.bottom()));
        painter.rect_filled(seg, 0.0, section_color(p, s));
        if pointer.is_some_and(|pos| seg.x_range().contains(pos.x)) {
            hover = Some((label.to_string(), tokens));
        }
        x += w;
    }
    // Round the ends again over the square segments.
    painter.rect_stroke(bar, 7.0, Stroke::new(2.0, p.card), egui::StrokeKind::Outside);
    if hover.is_none() {
        if let Some(pos) = pointer {
            let free = r.input_budget.saturating_sub(r.total_tokens);
            hover = Some(if pos.x >= reserve_x { (t.reserved.to_string(), r.context_window - r.input_budget) } else { (t.free.to_string(), free) });
        }
    }
    if let Some((label, tokens)) = hover {
        resp.on_hover_text_at_pointer(format!("{label}: {} ({})", fmt_exact(lang, tokens as i64), fmt_percent(lang, tokens as f64 / window as f64)));
    }
}

/// A section header row: caret, color swatch, label, tokens and share. Returns whether it is open.
#[allow(clippy::too_many_arguments)]
fn section_row(ui: &mut egui::Ui, id: &str, color: Color32, label: &str, tokens: usize, share: f64, lang: &Lang, p: &Palette, expandable: bool) -> bool {
    let id = egui::Id::unique(("context-view-section", id));
    let mut open = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), if expandable { Sense::click() } else { Sense::hover() });
    if resp.hovered() && expandable {
        ui.painter().rect_filled(rect, 6.0, p.sidebar_hover);
    }
    let painter = ui.painter();
    let mut x = rect.left() + 6.0;
    if expandable {
        style::paint_chevron(painter, Pos2::new(x + 4.0, rect.center().y), 13.0, if open { 1.0 } else { 0.0 }, p.muted_fg);
    }
    x += 14.0;
    painter.rect_filled(Rect::from_center_size(Pos2::new(x + 5.0, rect.center().y), Vec2::splat(10.0)), 2.0, color);
    x += 18.0;
    painter.text(Pos2::new(x, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(14.0), p.fg);
    let right = format!("{}  ·  {}", fmt_exact(lang, tokens as i64), fmt_percent(lang, share));
    painter.text(Pos2::new(rect.right() - 14.0, rect.center().y), Align2::RIGHT_CENTER, right, FontId::proportional(13.0), p.muted_fg);
    if resp.clicked() {
        open = !open;
        ui.data_mut(|d| d.insert_temp(id, open));
    }
    open && expandable
}

/// An indented row inside a section. Returns whether it is open.
#[allow(clippy::too_many_arguments)]
fn sub_row(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, label: &str, detail: &str, tokens: usize, lang: &Lang, p: &Palette, expandable: bool) -> bool {
    let id = egui::Id::unique(("context-view-sub", id));
    let mut open = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), if expandable { Sense::click() } else { Sense::hover() });
    if resp.hovered() && expandable {
        ui.painter().rect_filled(rect, 5.0, p.sidebar_hover);
    }
    let painter = ui.painter();
    let x = rect.left() + 38.0;
    if expandable {
        style::paint_chevron(painter, Pos2::new(x - 10.0, rect.center().y), 12.0, if open { 1.0 } else { 0.0 }, p.muted_fg);
    }
    let galley = painter.layout_no_wrap(label.to_string(), FontId::proportional(13.0), p.fg);
    let label_w = galley.size().x;
    painter.galley(Pos2::new(x, rect.center().y - galley.size().y / 2.0), galley, p.fg);
    if !detail.is_empty() {
        painter.text(Pos2::new(x + label_w + 8.0, rect.center().y), Align2::LEFT_CENTER, detail, FontId::proportional(12.0), p.muted_fg);
    }
    painter.text(Pos2::new(rect.right() - 14.0, rect.center().y), Align2::RIGHT_CENTER, fmt_exact(lang, tokens as i64), FontId::proportional(12.5), p.muted_fg);
    if resp.clicked() {
        open = !open;
        ui.data_mut(|d| d.insert_temp(id, open));
    }
    open && expandable
}

/// A small muted line aligned with the sub rows.
fn note(ui: &mut egui::Ui, text: &str, p: &Palette) {
    ui.horizontal_wrapped(|ui| {
        ui.add_space(38.0);
        ui.label(RichText::new(text).size(12.0).color(p.muted_fg));
    });
}

/// Named items (files, skills, tools) with their tokens; long lists fold after `shown`.
fn item_list(ui: &mut egui::Ui, t: &ContextTr, lang: &Lang, p: &Palette, id: impl std::hash::Hash + std::fmt::Debug, items: &[(String, usize)], shown: usize) {
    let id = egui::Id::unique(("context-view-items", id));
    let mut all = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    let count = if all { items.len() } else { items.len().min(shown) };
    for (name, tokens) in &items[..count] {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), Sense::hover());
        let painter = ui.painter();
        painter.text(Pos2::new(rect.left() + 56.0, rect.center().y), Align2::LEFT_CENTER, name, FontId::monospace(12.0), p.muted_fg);
        painter.text(Pos2::new(rect.right() - 14.0, rect.center().y), Align2::RIGHT_CENTER, fmt_exact(lang, *tokens as i64), FontId::proportional(12.0), p.muted_fg);
    }
    if items.len() > shown {
        ui.horizontal(|ui| {
            ui.add_space(52.0);
            let text = if all { t.show_less.to_string() } else { t.show_all.replace("{n}", &items.len().to_string()) };
            if ui.link(RichText::new(text).size(12.0)).clicked() {
                all = !all;
                ui.data_mut(|d| d.insert_temp(id, all));
            }
        });
    }
}

fn last_request(ui: &mut egui::Ui, t: &ContextTr, lang: &Lang, p: &Palette, r: &ContextReport) {
    ui.label(RichText::new(t.last_request).family(crate::style::sb()));
    let Some(l) = &r.last_request else {
        ui.label(RichText::new(t.no_last_request).size(12.5).color(p.muted_fg));
        return;
    };
    let ago = (chrono::Utc::now().timestamp_millis() - l.at_ms).max(0);
    let mut sub = t.last_request_sub.to_string();
    if l.at_ms > 0 {
        sub.push_str(&format!(" · {}", t.ago.replace("{t}", &fmt_ago(lang, ago))));
    }
    ui.label(RichText::new(sub).size(12.0).color(p.muted_fg));
    ui.add_space(4.0);
    let window = if l.context_window_tokens > 0 { l.context_window_tokens } else { r.context_window as i64 };
    let rows: Vec<(&str, String)> = [
        Some((t.input, fmt_exact(lang, l.prompt_tokens))),
        (l.prompt_tokens > 0).then(|| (t.cached, format!("{}  ({})", fmt_exact(lang, l.cached_tokens), fmt_percent(lang, l.cached_tokens as f64 / l.prompt_tokens as f64)))),
        (l.cache_write_tokens > 0).then(|| (t.cache_write, fmt_exact(lang, l.cache_write_tokens))),
        Some((t.output, fmt_exact(lang, l.completion_tokens))),
        (window > 0).then(|| (t.window_used, fmt_percent(lang, l.prompt_tokens as f64 / window as f64))),
    ]
    .into_iter()
    .flatten()
    .collect();
    ui.spacing_mut().interact_size.y = 18.0;
    egui::Grid::new("context-view-last").num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
        for (k, v) in rows {
            ui.label(RichText::new(k).size(12.5).color(p.muted_fg));
            ui.label(RichText::new(v).size(12.5));
            ui.end_row();
        }
    });
    // Real input against the window: grey is input, the orange part was read from the cache.
    if window > 0 {
        ui.add_space(4.0);
        let (bar, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 6.0), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(bar, 3.0, p.secondary);
        let used = (l.prompt_tokens as f32 / window as f32).clamp(0.0, 1.0);
        let cached = (l.cached_tokens as f32 / window as f32).clamp(0.0, used);
        painter.rect_filled(Rect::from_min_size(bar.min, egui::vec2(bar.width() * used, bar.height())), 3.0, p.muted_fg.gamma_multiply(0.5));
        painter.rect_filled(Rect::from_min_size(bar.min, egui::vec2(bar.width() * cached, bar.height())), 3.0, p.warn);
    }
}

fn fmt_ago(lang: &Lang, ms: i64) -> String {
    let s = ms / 1000;
    if s < 60 {
        fmt_duration(lang, ms.max(1000))
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else if s < 86_400 {
        format!("{} h", s / 3600)
    } else {
        format!("{} d", s / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use punibot_core::config::Config;
    use punibot_core::context::{can_compact, wire_from, Archive, Keep};
    use punibot_core::db::{DbStore, StoredMessage};
    use punibot_core::state::{TemporaryChat, WorkspaceScope};

    /// The window tells what a turn does: the summary is the first message of the
    /// conversation, no part of the system prompt, and a temporary chat gets one
    /// like any other.
    #[tokio::test]
    async fn the_window_says_what_a_turn_does() {
        let wire = wire_from(&[], &Archive { summary: "what was said before".into(), ..Default::default() }, false, None);
        assert!(wire[0]["role"] == "user" && wire[0]["content"].as_str().unwrap().contains("what was said before"));
        assert!(ContextTr::EN.archived_note.contains("at the head of the conversation") && ContextTr::VI.archived_note.contains("ở đầu cuộc trò chuyện"));

        let root = std::env::temp_dir().join(format!("puni-context-view-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let state = AppState::new(Config::default(), DbStore::open(&root.join("s.sqlite3")).unwrap());
        let said: Vec<StoredMessage> = (0..20i64)
            .map(|i| StoredMessage { role: if i % 2 == 0 { "user" } else { "assistant" }.into(), content: format!("{i} {}", "old words ".repeat(400)), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: 1_800_000_000_000 + i, unseen: None })
            .collect();
        let chat = TemporaryChat { scope: WorkspaceScope::new(&root.to_string_lossy(), true), model_messages: said, archive: Default::default(), thread_events: Vec::new() };
        state.temporary_chats.write().await.insert("t".into(), chat);
        assert!(can_compact(&state, "websocket:t", Some("t"), Keep::Tail(2_000)).await);
        assert!(!ContextTr::KEYS.iter().any(|(_, en)| en.contains("cannot be compacted")));
        let _ = std::fs::remove_dir_all(root);
    }
}
