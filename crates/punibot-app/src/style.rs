//! Look and feel, modelled on the Claude desktop app: neutral greys with a
//! slight warm cast and one colour, orange, for primary actions and active
//! marks. Geometry: 8 px buttons, inputs and chips, 12 px cards and menus,
//! 16–18 px dialogs and the composer; hairline borders, faint shadows.
//! Hover and press states ease in over 140 ms (`hover_t`). DM Sans when
//! installed, else Segoe UI; headings in semibold. Icons are Phosphor
//! (`icons.rs`). Shared widgets live here: buttons, `search_input`,
//! `slider`, `switch`/`check`, `segmented`, `section`/`card`, `row_rule`,
//! menus; scrolling lists of cards call `scroll_gutter` first.

use crate::icons::{self, Icon};
use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Margin, RichText, Shadow, Stroke, Theme};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, Ordering};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// The main area.
    pub bg: Color32,
    /// Titles and strong text.
    pub fg: Color32,
    /// Running text.
    pub body: Color32,
    /// Secondary text and idle icons.
    pub muted_fg: Color32,
    /// The sidebar: warm, a step below `bg`.
    pub sidebar: Color32,
    pub sidebar_fg: Color32,
    pub sidebar_muted: Color32,
    pub sidebar_selected: Color32,
    pub sidebar_hover: Color32,
    pub border: Color32,
    /// Borders that must be seen (inputs, hovered controls).
    pub border_strong: Color32,
    /// Quiet fills: chips, code, toggles' track.
    pub secondary: Color32,
    /// Composer card, user messages and popups.
    pub card: Color32,
    /// The user's messages.
    pub bubble: Color32,
    /// Primary actions (send, save): ink.
    pub primary: Color32,
    pub primary_fg: Color32,
    /// The fox orange.
    pub accent: Color32,
    pub accent_soft: Color32,
    /// Lines of the activity rail.
    pub rail: Color32,
    pub link: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub danger: Color32,
    pub danger_bg: Color32,
    pub shadow: Color32,
}

pub const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    fg: Color32::from_rgb(0x14, 0x14, 0x13),
    body: Color32::from_rgb(0x2B, 0x2B, 0x29),
    muted_fg: Color32::from_rgb(0x73, 0x72, 0x6C),
    sidebar: Color32::from_rgb(0xF7, 0xF7, 0xF5),
    sidebar_fg: Color32::from_rgb(0x3D, 0x3D, 0x3A),
    // 4.7:1 on the sidebar (was #8C8B85, 3.2:1, too faint for 12 px captions).
    sidebar_muted: Color32::from_rgb(0x70, 0x6F, 0x69),
    sidebar_selected: Color32::from_rgb(0xE8, 0xE8, 0xE4),
    sidebar_hover: Color32::from_rgb(0xEF, 0xEF, 0xEC),
    border: Color32::from_rgb(0xE6, 0xE6, 0xE2),
    border_strong: Color32::from_rgb(0xD3, 0xD3, 0xCE),
    secondary: Color32::from_rgb(0xF3, 0xF3, 0xF0),
    card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    bubble: Color32::from_rgb(0xF1, 0xF1, 0xEE),
    primary: Color32::from_rgb(0xF2, 0x59, 0x1A),
    primary_fg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    accent: Color32::from_rgb(0xF2, 0x59, 0x1A),
    accent_soft: Color32::from_rgb(0xFF, 0xF0, 0xE8),
    rail: Color32::from_rgb(0xE6, 0xE6, 0xE2),
    link: Color32::from_rgb(0xC2, 0x41, 0x0C),
    ok: Color32::from_rgb(0x16, 0xA3, 0x6E),
    warn: Color32::from_rgb(0xA1, 0x62, 0x07),
    danger: Color32::from_rgb(0xD4, 0x45, 0x45),
    danger_bg: Color32::from_rgb(0xFD, 0xEE, 0xEE),
    shadow: Color32::from_rgba_premultiplied(0, 0, 0, 16),
};

pub const DARK: Palette = Palette {
    bg: Color32::from_rgb(0x26, 0x26, 0x24),
    fg: Color32::from_rgb(0xFA, 0xF9, 0xF5),
    body: Color32::from_rgb(0xE5, 0xE4, 0xDE),
    muted_fg: Color32::from_rgb(0xA3, 0xA1, 0x98),
    sidebar: Color32::from_rgb(0x1F, 0x1E, 0x1D),
    sidebar_fg: Color32::from_rgb(0xD6, 0xD5, 0xCE),
    // 5.7:1 on the dark sidebar (was #8A8880, 3.5:1 on a selected row).
    sidebar_muted: Color32::from_rgb(0x99, 0x97, 0x90),
    sidebar_selected: Color32::from_rgb(0x35, 0x34, 0x32),
    sidebar_hover: Color32::from_rgb(0x2B, 0x2A, 0x28),
    border: Color32::from_rgb(0x3A, 0x39, 0x37),
    border_strong: Color32::from_rgb(0x4F, 0x4E, 0x4B),
    secondary: Color32::from_rgb(0x38, 0x37, 0x35),
    card: Color32::from_rgb(0x30, 0x30, 0x2E),
    bubble: Color32::from_rgb(0x1A, 0x19, 0x18),
    primary: Color32::from_rgb(0xF2, 0x6B, 0x3A),
    primary_fg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    accent: Color32::from_rgb(0xF2, 0x6B, 0x3A),
    accent_soft: Color32::from_rgb(0x3D, 0x24, 0x18),
    rail: Color32::from_rgb(0x3A, 0x39, 0x37),
    link: Color32::from_rgb(0xF5, 0x9A, 0x70),
    ok: Color32::from_rgb(0x2F, 0xBF, 0x8A),
    warn: Color32::from_rgb(0xE0, 0xA8, 0x4A),
    danger: Color32::from_rgb(0xE0, 0x70, 0x70),
    danger_bg: Color32::from_rgb(0x3A, 0x1F, 0x1D),
    shadow: Color32::from_rgba_premultiplied(0, 0, 0, 110),
};

static ACTIVE_LIGHT: AtomicPtr<Palette> = AtomicPtr::new(std::ptr::null_mut());
static ACTIVE_DARK: AtomicPtr<Palette> = AtomicPtr::new(std::ptr::null_mut());
static IS_CUSTOM_THEME: AtomicBool = AtomicBool::new(false);
static CORNER_RADIUS: AtomicU8 = AtomicU8::new(12);

fn is_custom_theme() -> bool {
    IS_CUSTOM_THEME.load(Ordering::Acquire)
}

pub fn corner_radius() -> u8 {
    CORNER_RADIUS.load(Ordering::Relaxed)
}

fn widget_radius() -> u8 {
    (corner_radius() as u32 * 2 / 3).max(4) as u8
}

fn from_theme_palette(tp: &punibot_core::theme::ThemePalette) -> Palette {
    let rgb = |[r, g, b]: [u8; 3]| Color32::from_rgb(r, g, b);
    let [sr, sg, sb, sa] = tp.shadow;
    Palette {
        bg: rgb(tp.bg),
        fg: rgb(tp.fg),
        body: rgb(tp.body),
        muted_fg: rgb(tp.muted_fg),
        sidebar: rgb(tp.sidebar),
        sidebar_fg: rgb(tp.sidebar_fg),
        sidebar_muted: rgb(tp.sidebar_muted),
        sidebar_selected: rgb(tp.sidebar_selected),
        sidebar_hover: rgb(tp.sidebar_hover),
        border: rgb(tp.border),
        border_strong: rgb(tp.border_strong),
        secondary: rgb(tp.secondary),
        card: rgb(tp.card),
        bubble: rgb(tp.bubble),
        primary: rgb(tp.primary),
        primary_fg: rgb(tp.primary_fg),
        accent: rgb(tp.accent),
        accent_soft: rgb(tp.accent_soft),
        rail: rgb(tp.rail),
        link: rgb(tp.link),
        ok: rgb(tp.ok),
        warn: rgb(tp.warn),
        danger: rgb(tp.danger),
        danger_bg: rgb(tp.danger_bg),
        // (A theme gives plain RGBA. Taken as premultiplied, a light colour would
        // shine around dialogs and cards instead of darkening what is below.)
        shadow: Color32::from_rgba_unmultiplied(sr, sg, sb, sa),
    }
}

fn store_palette(slot: &AtomicPtr<Palette>, next: Palette) {
    let cur = slot.load(Ordering::Acquire);
    if !cur.is_null() {
        // SAFETY: non-null pointers stored here come from `Box::into_raw` and are never freed.
        if unsafe { *cur } == next {
            return;
        }
    }
    slot.store(Box::into_raw(Box::new(next)), Ordering::Release);
}

fn active_palette(dark: bool) -> &'static Palette {
    let ptr = if dark {
        ACTIVE_DARK.load(Ordering::Acquire)
    } else {
        ACTIVE_LIGHT.load(Ordering::Acquire)
    };
    if ptr.is_null() {
        if dark { &DARK } else { &LIGHT }
    } else {
        // SAFETY: non-null pointers stored here come from `Box::into_raw` and are never freed.
        unsafe { &*ptr }
    }
}

fn color_luma(c: Color32) -> u32 {
    (c.r() as u32 * 299 + c.g() as u32 * 587 + c.b() as u32 * 114) / 1000
}

pub fn apply_theme(ctx: &egui::Context, resolved: &punibot_core::theme::ResolvedTheme) {
    if resolved.is_default {
        ACTIVE_LIGHT.store(std::ptr::null_mut(), Ordering::Release);
        ACTIVE_DARK.store(std::ptr::null_mut(), Ordering::Release);
        IS_CUSTOM_THEME.store(false, Ordering::Release);
    } else {
        store_palette(&ACTIVE_LIGHT, from_theme_palette(&resolved.light));
        store_palette(&ACTIVE_DARK, from_theme_palette(&resolved.dark));
        IS_CUSTOM_THEME.store(true, Ordering::Release);
    }
    CORNER_RADIUS.store(resolved.corner_radius.clamp(4, 20), Ordering::Relaxed);
    ctx.set_visuals_of(Theme::Light, visuals(active_palette(false), false));
    ctx.set_visuals_of(Theme::Dark, visuals(active_palette(true), true));
}

/// Hover / pressed fill of the orange buttons: Mistral's primary-deep.
pub fn primary_hover(dark: bool) -> Color32 {
    if !is_custom_theme() {
        // Deeper on hover in both themes: a lighter orange would wash out the
        // white arrow on the send button.
        return if dark { Color32::from_rgb(0xDC, 0x57, 0x22) } else { Color32::from_rgb(0xD9, 0x41, 0x00) };
    }
    let primary = active_palette(dark).primary;
    if color_luma(primary) < 60 {
        mix(primary, Color32::WHITE, 0.14)
    } else {
        mix(primary, Color32::BLACK, 0.15)
    }
}

/// The fill of orange buttons with words on them (Save, Allow), and its
/// hover: a step deeper than the brand orange, so white text reads at
/// 4.5:1 (on #F2591A it is 3.4:1). The round send button keeps the brand
/// orange: an icon needs 3:1.
pub fn button_orange() -> (Color32, Color32) {
    if !is_custom_theme() {
        (Color32::from_rgb(0xCF, 0x4A, 0x12), Color32::from_rgb(0xB5, 0x3F, 0x0E))
    } else {
        (active_palette(true).primary, primary_hover(true))
    }
}

/// The far-left icon rail: a peach strip a step warmer than the list panel
/// (deeper than the canvas in the dark theme). Its icons are muted ink; the
/// open section is a gradient-orange tile.
#[allow(dead_code)]
pub fn rail_bg(dark: bool) -> Color32 {
    if dark { Color32::from_rgb(0x12, 0x0D, 0x0A) } else { Color32::from_rgb(0xFF, 0xF1, 0xE6) }
}

/// The two ends of the sunset gradient every primary action is filled
/// with: orange on the left, amber on the right.
pub fn primary_gradient(dark: bool) -> (Color32, Color32) {
    // Flat in the clean look: both ends are the action orange. Give the
    // second a different colour to bring the gradient back everywhere.
    let c = active_palette(dark).primary;
    (c, c)
}

/// A rounded rect filled with a left-to-right gradient. A mesh has no
/// anti-aliasing, so a smooth rounded rect in the middle colour goes under
/// it and the mesh sits half a pixel inside.
pub fn gradient_rect(painter: &egui::Painter, rect: egui::Rect, radius: f32, left: Color32, right: Color32) {
    painter.rect_filled(rect, radius, mix(left, right, 0.5));
    let rect = rect.shrink(0.6);
    let r = (radius - 0.6).max(0.0).min(rect.width() / 2.0).min(rect.height() / 2.0);
    let col = |x: f32| mix(left, right, (x - rect.left()) / rect.width().max(1.0));
    let mut mesh = egui::Mesh::default();
    let c = rect.center();
    mesh.colored_vertex(c, col(c.x));
    let corners = [
        (rect.right() - r, rect.top() + r, -90.0f32),
        (rect.right() - r, rect.bottom() - r, 0.0),
        (rect.left() + r, rect.bottom() - r, 90.0),
        (rect.left() + r, rect.top() + r, 180.0),
    ];
    const N: u32 = 6;
    for (cx, cy, a0) in corners {
        for i in 0..=N {
            let a = (a0 + 90.0 * i as f32 / N as f32).to_radians();
            let p = egui::pos2(cx + r * a.cos(), cy + r * a.sin());
            mesh.colored_vertex(p, col(p.x));
        }
    }
    let count = 4 * (N + 1);
    for i in 0..count {
        mesh.add_triangle(0, 1 + i, 1 + (i + 1) % count);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// The warm glow rising from the foot of an empty chat, like the light
/// left on the horizon after sunset: clear at 45 % of the height, peach at
/// the bottom edge.
#[allow(dead_code)]
pub fn horizon_glow(painter: &egui::Painter, rect: egui::Rect, dark: bool) {
    let bottom = if dark { Color32::from_rgba_unmultiplied(0xFF, 0x6B, 0x2C, 34) } else { Color32::from_rgb(0xFF, 0xE2, 0xCC) };
    let top = rect.top() + rect.height() * 0.45;
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(egui::pos2(rect.left(), top), Color32::TRANSPARENT);
    mesh.colored_vertex(egui::pos2(rect.right(), top), Color32::TRANSPARENT);
    mesh.colored_vertex(egui::pos2(rect.right(), rect.bottom()), bottom);
    mesh.colored_vertex(egui::pos2(rect.left(), rect.bottom()), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// 0‥1, easing toward 1 while the widget is hovered: every hover fill in
/// the app fades in and out over 140 ms instead of snapping.
pub fn hover_t(ui: &egui::Ui, resp: &egui::Response) -> f32 {
    eased_bool(ui.ctx(), resp.id.with("hover"), resp.hovered() && ui.is_enabled(), 0.14)
}

/// 0‥1 toward `on` over `secs`, eased out: most of the change at once, then
/// it settles. The curve is laid over one continuous ramp, so turning back
/// halfway goes on from where it is (egui's own eased version mirrors the
/// curve on the way back and jumps).
pub fn eased_bool(ctx: &egui::Context, id: egui::Id, on: bool, secs: f32) -> f32 {
    egui::emath::easing::cubic_out(ctx.animate_bool_with_time(id, on, secs))
}

/// `a` blended toward `b` by `t` (premultiplied, so transparent works).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()), f(a.a(), b.a()))
}

/// The brand's closing band: five equal blocks from red to yellow, drawn
/// across `rect` (3 px tall at the foot of the sidebar).
#[allow(dead_code)]
pub fn sunset_stripe(painter: &egui::Painter, rect: egui::Rect) {
    const BLOCKS: [Color32; 5] = [
        Color32::from_rgb(0xE1, 0x05, 0x00),
        Color32::from_rgb(0xFA, 0x52, 0x0F),
        Color32::from_rgb(0xFF, 0x82, 0x05),
        Color32::from_rgb(0xFF, 0xAF, 0x00),
        Color32::from_rgb(0xFF, 0xD8, 0x00),
    ];
    let w = rect.width() / BLOCKS.len() as f32;
    for (i, c) in BLOCKS.iter().enumerate() {
        let x = rect.left() + w * i as f32;
        painter.rect_filled(egui::Rect::from_min_max(egui::pos2(x, rect.top()), egui::pos2(x + w + 0.5, rect.bottom())), 0.0, *c);
    }
}

pub fn palette(ui: &egui::Ui) -> &'static Palette {
    active_palette(ui.visuals().dark_mode)
}

/// The Segoe UI Semibold family (see `fonts.rs`).
pub fn sb() -> FontFamily {
    FontFamily::Name("sb".into())
}

/// The display family: the semibold sans face (see `fonts.rs`), kept as a
/// family of its own so the greeting and page titles can change face in
/// one place.
pub fn display() -> FontFamily {
    FontFamily::Name("display".into())
}

/// Display text of `size`.
pub fn display_text(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).family(display()).size(size)
}

/// Semibold text of `size`.
pub fn strong(text: impl Into<String>, size: f32) -> RichText {
    // MiniMax sets every heading in semibold (600).
    RichText::new(text).family(sb()).size(size)
}

fn visuals(p: &Palette, dark: bool) -> egui::Visuals {
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.panel_fill = p.bg;
    v.window_fill = p.card;
    v.extreme_bg_color = p.card;
    v.text_edit_bg_color = Some(p.card);
    v.faint_bg_color = p.secondary;
    v.code.bg_color = p.secondary;
    v.hyperlink_color = p.link;
    v.override_text_color = Some(p.body);
    v.weak_text_color = Some(p.muted_fg);
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.danger;
    let cr = corner_radius();
    v.window_corner_radius = CornerRadius::same(cr.saturating_add(4));
    v.menu_corner_radius = CornerRadius::same(cr);
    v.window_stroke = Stroke::new(1.0, p.border);
    // Mostly flat: Mistral's modal (0 16 48 -8) and card (0 4 12) levels only.
    v.window_shadow = Shadow { offset: [0, 16], blur: 48, spread: 0, color: p.shadow.gamma_multiply(2.0) };
    v.popup_shadow = Shadow { offset: [0, 4], blur: 12, spread: 0, color: p.shadow };
    // Selected text and labels: a soft orange tint.
    v.selection.bg_fill = p.accent_soft;
    v.selection.stroke = Stroke::new(1.5, p.accent);
    v.slider_trailing_fill = true;
    v.handle_shape = egui::style::HandleShape::Circle;
    let r = CornerRadius::same(widget_radius());
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.bg;
    w.noninteractive.weak_bg_fill = p.bg;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.body);
    w.noninteractive.corner_radius = r;
    // Buttons are outlined cards; checkboxes and slider rails sit on `secondary`.
    w.inactive.bg_fill = if dark { p.border_strong } else { p.secondary };
    w.inactive.weak_bg_fill = p.card;
    w.inactive.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.inactive.fg_stroke = Stroke::new(1.0, p.fg);
    w.inactive.corner_radius = r;
    w.hovered.bg_fill = p.sidebar_selected;
    w.hovered.weak_bg_fill = p.sidebar_hover;
    w.hovered.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.hovered.fg_stroke = Stroke::new(1.5, p.fg);
    w.hovered.corner_radius = r;
    w.hovered.expansion = 0.0;
    w.active.bg_fill = p.sidebar_selected;
    w.active.weak_bg_fill = p.sidebar_selected;
    w.active.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.active.fg_stroke = Stroke::new(1.5, p.fg);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;
    w.open.bg_fill = p.sidebar_selected;
    w.open.weak_bg_fill = p.sidebar_hover;
    w.open.bg_stroke = Stroke::new(1.0, p.border_strong);
    w.open.corner_radius = r;
    v
}

/// egui's own easing (folding sections, `animate_bool`): long enough to
/// follow, short enough never to wait on.
pub const ANIMATION_TIME: f32 = 0.18;

pub fn install(ctx: &egui::Context) {
    ctx.set_visuals_of(Theme::Light, visuals(active_palette(false), false));
    ctx.set_visuals_of(Theme::Dark, visuals(active_palette(true), true));
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(12.0, 5.0);
        s.spacing.interact_size.y = 32.0;
        s.spacing.icon_width = 16.0;
        s.spacing.icon_width_inner = 9.0;
        s.spacing.menu_margin = Margin::same(6);
        s.spacing.window_margin = Margin::same(18);
        s.animation_time = if motion() { ANIMATION_TIME } else { 0.0 };
        // A thin floating scroll bar: softly visible at rest so position is
        // always legible and easy to grab; expands slightly on hover. It takes
        // no room; lists of cards leave a gutter for it themselves (`scroll_gutter`).
        s.spacing.scroll = egui::style::ScrollStyle::floating();
        s.spacing.scroll.bar_width = 9.0;
        s.spacing.scroll.floating_width = 5.0;
        s.spacing.scroll.handle_min_length = 32.0;
        s.spacing.scroll.foreground_color = true;
        s.spacing.scroll.dormant_handle_opacity = 0.16;
        s.spacing.scroll.active_handle_opacity = 0.42;
        s.spacing.scroll.interact_handle_opacity = 0.68;
        s.spacing.scroll.active_background_opacity = 0.04;
        s.spacing.scroll.interact_background_opacity = 0.08;
        use egui::TextStyle;
        s.text_styles.insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Button, FontId::new(14.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Small, FontId::new(12.0, FontFamily::Proportional));
        s.text_styles.insert(TextStyle::Heading, FontId::new(24.0, sb()));
        s.text_styles.insert(TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace));
    });
}

fn focus_ring(ui: &egui::Ui, resp: &egui::Response, rect: egui::Rect, radius: f32) {
    if resp.has_focus() {
        let p = palette(ui);
        ui.painter().rect_stroke(rect.expand(1.0), radius + 1.0, Stroke::new(2.0, p.accent), egui::StrokeKind::Outside);
    }
}

/// A borderless square icon button that shows a soft fill on hover.
pub fn icon_button(ui: &mut egui::Ui, icon: Icon, tip: &str) -> egui::Response {
    icon_button_sized(ui, icon, tip, 28.0, false)
}

/// `icon_button` with a size and an "on" state (filled, full colour).
pub fn icon_button_sized(ui: &mut egui::Ui, icon: Icon, tip: &str, side: f32, on: bool) -> egui::Response {
    let p = palette(ui);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
    let r = if side >= 32.0 { 8.0 } else { 6.0 };
    let t = hover_t(ui, &resp);
    if on {
        ui.painter().rect_filled(rect, r, p.sidebar_selected);
    } else if t > 0.0 {
        ui.painter().rect_filled(rect, r, mix(Color32::TRANSPARENT, p.sidebar_hover, t));
    }
    let color = if on { p.fg } else { mix(p.muted_fg, p.fg, t) };
    icons::paint(ui.painter(), egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)), icon, color);
    focus_ring(ui, &resp, rect, r);
    if tip.is_empty() { resp } else { resp.on_hover_text(tip) }
}

/// Rounded "pill" button: an optional leading icon, the text, and a trailing
/// chevron when it opens a menu. `filled` draws an outlined chip; otherwise
/// it is a ghost button that only shows a fill on hover.
pub fn pill_with(ui: &mut egui::Ui, icon: Option<Icon>, text: &str, filled: bool, menu: bool) -> egui::Response {
    let p = palette(ui);
    let font = FontId::proportional(13.0);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, p.fg);
    let lead = if icon.is_some() { 22.0 } else { 0.0 };
    let trail = if menu { 18.0 } else { 0.0 };
    let pad = if filled { 12.0 } else { 8.0 };
    let size = egui::vec2(galley.size().x + pad * 2.0 + lead + trail, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let t = hover_t(ui, &resp);
    let fill = mix(if filled { p.card } else { Color32::TRANSPARENT }, p.sidebar_hover, t);
    ui.painter().rect_filled(rect, 8.0, fill);
    if filled {
        ui.painter().rect_stroke(rect, 8.0, Stroke::new(1.0, mix(p.border, p.border_strong, t)), egui::StrokeKind::Inside);
    }
    let color = if filled { p.fg } else { mix(p.muted_fg, p.fg, t) };
    let mut x = rect.left() + pad;
    if let Some(ic) = icon {
        icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(x + 8.0, rect.center().y), egui::vec2(16.0, 16.0)), ic, if filled { p.muted_fg } else { color });
        x += lead;
    }
    let gw = galley.size().x;
    ui.painter().galley_with_override_text_color(egui::pos2(x, rect.center().y - galley.size().y / 2.0), galley, color);
    if menu {
        let c = egui::pos2(x + gw + 11.0, rect.center().y);
        icons::paint(ui.painter(), egui::Rect::from_center_size(c, egui::vec2(14.0, 14.0)), Icon::CHEVRON_DOWN, p.muted_fg);
    }
    focus_ring(ui, &resp, rect, 8.0);
    resp
}

/// A switch among the quiet buttons under the composer: plain text like its
/// neighbours while off, filled with an orange icon while on.
pub fn mode_pill(ui: &mut egui::Ui, icon: Icon, text: &str, on: bool) -> egui::Response {
    let p = palette(ui);
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.0), p.fg);
    let text_w = if text.is_empty() { 0.0 } else { galley.size().x + 6.0 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(text_w + 32.0, 28.0), egui::Sense::click());
    let t = hover_t(ui, &resp);
    let how_on = ui.ctx().animate_bool_with_time(resp.id.with("on"), on, 0.14);
    ui.painter().rect_filled(rect, 8.0, mix(mix(Color32::TRANSPARENT, p.sidebar_hover, t), p.secondary, how_on));
    let color = mix(p.muted_fg, p.fg, t.max(how_on));
    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 16.0, rect.center().y), egui::vec2(16.0, 16.0)), icon, mix(color, p.accent, how_on));
    ui.painter().galley_with_override_text_color(egui::pos2(rect.left() + 30.0, rect.center().y - galley.size().y / 2.0), galley, color);
    focus_ring(ui, &resp, rect, 8.0);
    resp
}

/// Text-only pill.
pub fn pill(ui: &mut egui::Ui, text: &str, filled: bool) -> egui::Response {
    pill_with(ui, None, text, filled, false)
}

/// The send/stop button of the composer: an orange rounded square with an
/// arrow (it fades in from grey as soon as there is something to send), or
/// a red-tinted stop control while running.
pub fn send_button(ui: &mut egui::Ui, stop: bool, enabled: bool) -> egui::Response {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), if enabled { egui::Sense::click() } else { egui::Sense::hover() });
    let t = if enabled { hover_t(ui, &resp) } else { 0.0 };
    // "Can send" eases in as text is typed; it is not carried over from the
    // Stop button (which is always enabled), or the empty send button would
    // flash orange for a moment when an answer ends.
    let ready_id = resp.id.with("ready");
    let was_stop_id = resp.id.with("was-stop");
    if stop || ui.ctx().data(|d| d.get_temp::<bool>(was_stop_id)).unwrap_or(false) {
        ui.ctx().animate_bool_with_time(ready_id, false, 0.0);
    }
    ui.ctx().data_mut(|d| d.insert_temp(was_stop_id, stop));
    let ready = ui.ctx().animate_bool_with_time(ready_id, enabled && !stop, 0.18);
    // A pressed button sinks by a pixel.
    let rect = if enabled && resp.is_pointer_button_down_on() { rect.shrink(1.0) } else { rect };
    let painter = ui.painter();
    const R: f32 = 18.0;
    if stop {
        painter.rect_filled(rect, R, mix(p.danger_bg, p.danger, t));
        painter.rect_stroke(rect, R, Stroke::new(1.0, p.danger.gamma_multiply(0.45 + 0.55 * t)), egui::StrokeKind::Inside);
        painter.rect_filled(egui::Rect::from_center_size(rect.center(), egui::vec2(11.0, 11.0)), 3.0, mix(p.danger, Color32::WHITE, t));
    } else {
        let (from, to) = primary_gradient(dark);
        let hover = primary_hover(dark);
        let fg = mix(p.muted_fg, p.primary_fg, ready);
        gradient_rect(painter, rect, R, mix(p.secondary, mix(from, hover, t), ready), mix(p.secondary, mix(to, hover, t * 0.6), ready));
        icons::paint(painter, egui::Rect::from_center_size(rect.center(), egui::vec2(20.0, 20.0)), Icon::ARROW_UP, fg);
    }
    focus_ring(ui, &resp, rect, R);
    resp
}

/// A 32 px button: `fill`, optional outline, icon + label in `fg`.
#[allow(clippy::too_many_arguments)]
fn solid_button(ui: &mut egui::Ui, icon: Option<Icon>, text: &str, fill: Color32, hover: Color32, fg: Color32, stroke: Option<Color32>, strong: bool, grad_to: Option<Color32>) -> egui::Response {
    let font = if strong { FontId::new(14.0, sb()) } else { FontId::proportional(14.0) };
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, fg);
    let lead = if icon.is_some() { 22.0 } else { 0.0 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2((galley.size().x + 28.0 + lead).max(72.0), 32.0), egui::Sense::click());
    let t = hover_t(ui, &resp);
    // A pressed button sinks by a pixel.
    let rect = if resp.is_pointer_button_down_on() { rect.shrink(1.0) } else { rect };
    match grad_to {
        Some(to) => gradient_rect(ui.painter(), rect, 8.0, mix(fill, hover, t), mix(to, hover, t * 0.6)),
        None => {
            ui.painter().rect_filled(rect, 8.0, mix(fill, hover, t));
        }
    }
    if let Some(c) = stroke {
        ui.painter().rect_stroke(rect, 8.0, Stroke::new(1.0, c), egui::StrokeKind::Inside);
    }
    let content_w = galley.size().x + lead;
    let mut x = rect.center().x - content_w / 2.0;
    if let Some(ic) = icon {
        icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(x + 8.0, rect.center().y), egui::vec2(16.0, 16.0)), ic, fg);
        x += lead;
    }
    ui.painter().galley(egui::pos2(x, rect.center().y - galley.size().y / 2.0), galley, fg);
    focus_ring(ui, &resp, rect, 8.0);
    resp
}

/// The one main action of a page or dialog: Mistral orange, 8 px corners.
pub fn primary_button(ui: &mut egui::Ui, icon: Option<Icon>, text: &str) -> egui::Response {
    let p = palette(ui);
    let (fill, hover) = if is_custom_theme() {
        (p.primary, primary_hover(ui.visuals().dark_mode))
    } else {
        button_orange()
    };
    solid_button(ui, icon, text, fill, hover, p.primary_fg, None, true, Some(fill))
}

/// A second action next to `primary_button` (Cancel, Close…): outlined card.
pub fn secondary_button(ui: &mut egui::Ui, icon: Option<Icon>, text: &str) -> egui::Response {
    let p = palette(ui);
    solid_button(ui, icon, text, p.card, p.sidebar_hover, p.fg, Some(p.border_strong), false, None)
}

/// A destructive action (Delete): red fill, white text.
pub fn danger_button(ui: &mut egui::Ui, icon: Option<Icon>, text: &str) -> egui::Response {
    let red = Color32::from_rgb(0xDC, 0x26, 0x26);
    solid_button(ui, icon, text, red, Color32::from_rgb(0xB9, 0x1C, 0x1C), Color32::WHITE, None, true, None)
}

/// A row of a context or overflow menu: icon and label, red for destructive ones.
pub fn menu_action(ui: &mut egui::Ui, icon: Icon, text: &str, danger: bool) -> egui::Response {
    let p = palette(ui);
    let color = if danger { if ui.visuals().dark_mode { p.danger } else { Color32::from_rgb(0xDC, 0x26, 0x26) } } else { p.fg };
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.5), color);
    // As wide as the menu's widest row, never stretched across the window.
    let width = (galley.size().x + 48.0).max(176.0).max(ui.min_rect().width());
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::click());
    let t = hover_t(ui, &resp);
    if t > 0.0 {
        ui.painter().rect_filled(rect, 7.0, mix(Color32::TRANSPARENT, if danger { p.danger_bg } else { p.sidebar_hover }, t));
    }
    let ic = if danger { color } else { mix(p.muted_fg, p.fg, t) };
    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 18.0, rect.center().y), egui::vec2(16.0, 16.0)), icon, ic);
    ui.painter().galley(egui::pos2(rect.left() + 36.0, rect.center().y - galley.size().y / 2.0), galley, color);
    focus_ring(ui, &resp, rect, 7.0);
    resp
}

/// A small outlined action on a list row (Edit, Pause, Delete…).
pub fn row_action(ui: &mut egui::Ui, icon: Icon, text: &str, danger: bool) -> egui::Response {
    let p = palette(ui);
    let enabled = ui.is_enabled();
    let red = if ui.visuals().dark_mode { p.danger } else { Color32::from_rgb(0xDC, 0x26, 0x26) };
    let color = if !enabled { p.muted_fg } else if danger { red } else { p.fg };
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(12.5), color);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 40.0, 28.0), egui::Sense::click());
    let t = hover_t(ui, &resp);
    ui.painter().rect_filled(rect, 8.0, mix(p.card, if danger { p.danger_bg } else { p.sidebar_hover }, t));
    ui.painter().rect_stroke(rect, 8.0, Stroke::new(1.0, mix(p.border, p.border_strong, t)), egui::StrokeKind::Inside);
    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 18.0, rect.center().y), egui::vec2(16.0, 16.0)), icon, if danger { color } else { p.muted_fg });
    ui.painter().galley(egui::pos2(rect.left() + 32.0, rect.center().y - galley.size().y / 2.0), galley, color);
    focus_ring(ui, &resp, rect, 8.0);
    resp
}

/// Call before a `ScrollArea` holding full-width cards: keeps 10 px on the
/// right for the scroll bar, so it never covers a card's edge.
pub fn scroll_gutter(ui: &mut egui::Ui) {
    ui.spacing_mut().scroll.floating_allocated_width = 10.0;
}

/// A hairline between the rows of a list inside a card, with even space
/// above and below.
pub fn row_rule(ui: &mut egui::Ui) {
    let p = palette(ui);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 13.0), egui::Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, p.border));
}

/// The loading spinner, in the accent colour.
pub fn spinner(ui: &mut egui::Ui, size: f32) -> egui::Response {
    let c = palette(ui).accent;
    ui.add(egui::Spinner::new().size(size).color(c))
}

/// A small filled status dot laid out inline (instead of a "●" glyph).
pub fn dot(ui: &mut egui::Ui, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(10.0, 14.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
    resp
}

/// A thin rule between menu groups.
pub fn menu_separator(ui: &mut egui::Ui) {
    let p = palette(ui);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.min_rect().width().max(176.0), 9.0), egui::Sense::hover());
    ui.painter().hline(rect.x_range().shrink(6.0), rect.center().y, Stroke::new(1.0, p.border));
}

/// The frame every dialog uses: card, hairline border, soft shadow, 22 px padding.
pub fn dialog_frame(ui_style: &egui::Style) -> egui::Frame {
    let dark = ui_style.visuals.dark_mode;
    let p = active_palette(dark);
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(corner_radius().saturating_add(4))
        .inner_margin(Margin::same(24))
        .shadow(Shadow { offset: [0, 16], blur: 48, spread: 0, color: p.shadow.gamma_multiply(2.0) })
}

/// A modal dialog with the app's frame and a soft backdrop.
pub fn modal(ctx: &egui::Context, id: &str) -> egui::Modal {
    let dark = ctx.global_style().visuals.dark_mode;
    egui::Modal::new(egui::Id::unique(id))
        .frame(dialog_frame(&ctx.global_style()))
        .backdrop_color(if dark { Color32::from_black_alpha(140) } else { Color32::from_rgba_unmultiplied(24, 24, 27, 70) })
}

/// The title of a dialog, with an optional line under it.
pub fn dialog_title(ui: &mut egui::Ui, title: &str, subtitle: Option<&str>) {
    let p = palette(ui);
    ui.label(strong(title, 17.0).color(p.fg));
    if let Some(s) = subtitle {
        ui.add_space(2.0);
        ui.add(egui::Label::new(RichText::new(s).size(13.0).color(p.muted_fg)).wrap());
    }
    ui.add_space(12.0);
}

/// The button row at the bottom of a dialog: right-aligned; add the main
/// action first (it ends up rightmost).
pub fn dialog_footer<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.add_space(16.0);
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 32.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        add(ui)
    })
    .inner
}

/// A full-width row with an icon (sidebar navigation, settings sections).
pub fn nav_row(ui: &mut egui::Ui, icon: Icon, label: &str, active: bool) -> egui::Response {
    nav_row_hint(ui, icon, label, active, None)
}

/// `nav_row` with a muted hint on the right (a keyboard shortcut), shown on hover.
pub fn nav_row_hint(ui: &mut egui::Ui, icon: Icon, label: &str, active: bool, hint: Option<&str>) -> egui::Response {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::click());
    let _ = dark;
    let t = hover_t(ui, &resp);
    // The open row is a soft grey fill that eases in; no marker, no colour.
    let on = ui.ctx().animate_bool_with_time(resp.id.with("on"), active, 0.16);
    let fill = mix(mix(Color32::TRANSPARENT, p.sidebar_hover, t), p.sidebar_selected, on);
    if fill.a() > 0 {
        ui.painter().rect_filled(rect, 8.0, fill);
    }
    let y = rect.center().y;
    let color = mix(p.sidebar_fg, p.fg, t.max(on));
    icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.left() + 17.0, y), egui::vec2(17.0, 17.0)), icon, color);
    ui.painter().text(egui::pos2(rect.left() + 36.0, y), egui::Align2::LEFT_CENTER, label, FontId::proportional(14.0), color);
    if let Some(h) = hint.filter(|_| resp.hovered()) {
        ui.painter().text(egui::pos2(rect.right() - 10.0, y), egui::Align2::RIGHT_CENTER, h, FontId::proportional(11.5), p.sidebar_muted);
    }
    focus_ring(ui, &resp, rect, 8.0);
    resp
}

/// Section caption in the sidebar ("Today", "Pinned", …), sentence case.
pub fn caption(ui: &mut egui::Ui, text: &str) {
    let p = palette(ui);
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.add_space(10.0);
        ui.label(RichText::new(text).size(12.0).color(p.sidebar_muted));
    });
    ui.add_space(4.0);
}

/// Page title row: a large semibold title and a muted line under it.
#[allow(dead_code)]
pub fn page_title(ui: &mut egui::Ui, title: &str, subtitle: Option<&str>) {
    let p = palette(ui);
    ui.label(strong(title, 24.0).color(p.fg));
    if let Some(s) = subtitle {
        ui.label(RichText::new(s).size(13.5).color(p.muted_fg));
    }
}

/// A small circular gauge (context window use): a track and an arc from
/// twelve o'clock.
pub fn paint_ring(painter: &egui::Painter, c: egui::Pos2, r: f32, frac: f32, color: Color32, track: Color32) {
    painter.circle_stroke(c, r, Stroke::new(2.0, track));
    let frac = frac.clamp(0.0, 1.0);
    if frac > 0.0 {
        let n = (frac * 40.0).ceil().max(2.0) as usize;
        let pts: Vec<egui::Pos2> = (0..=n)
            .map(|i| {
                let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * frac * i as f32 / n as f32;
                c + egui::vec2(a.cos(), a.sin()) * r
            })
            .collect();
        painter.add(egui::Shape::line(pts, Stroke::new(2.0, color)));
    }
}

/// A thin chevron (the set's 16 px stroke) pointing right, turned by
/// `turn` quarter turns clockwise (1.0 = pointing down).
pub fn paint_chevron(painter: &egui::Painter, c: egui::Pos2, size: f32, turn: f32, color: Color32) {
    let s = size / 16.0;
    let (sin, cos) = (turn * std::f32::consts::FRAC_PI_2).sin_cos();
    let rot = |x: f32, y: f32| c + egui::vec2(x * cos - y * sin, x * sin + y * cos) * s;
    let pts = vec![rot(-1.9, -3.75), rot(1.9, 0.0), rot(-1.9, 3.75)];
    let w = (1.25 * s).max(1.15);
    painter.circle_filled(pts[0], w / 2.0, color);
    painter.circle_filled(pts[2], w / 2.0, color);
    painter.add(egui::Shape::line(pts, Stroke::new(w, color)));
}

/// A drop-down with a thin chevron instead of egui's black triangle.
pub fn combo<'a>(id_salt: impl egui::AsIdSalt) -> egui::ComboBox<'a> {
    egui::ComboBox::from_id_salt(id_salt).icon(|ui, rect, _visuals, _open| {
        let p = palette(ui);
        paint_chevron(ui.painter(), rect.center(), 14.0, 1.0, p.muted_fg);
    })
}

/// A collapsible section whose chevron turns as it opens.
pub fn collapsing<'a>(text: impl egui::IntoAtoms<'a>) -> egui::CollapsingHeader<'a> {
    egui::CollapsingHeader::new(text).icon(|ui, openness, resp| {
        let p = palette(ui);
        let color = if resp.hovered() { p.fg } else { p.muted_fg };
        paint_chevron(ui.painter(), resp.rect.center(), 14.0, openness, color);
    })
}

/// An on/off switch: grey when off, fox orange when on.
pub fn switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let p = palette(ui);
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(32.0, 18.0), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let how_on = ui.ctx().animate_bool_responsive(resp.id, *on);
    let off = if resp.hovered() { p.border_strong.gamma_multiply(1.15) } else { p.border_strong };
    let fill = egui::lerp(egui::Rgba::from(off)..=egui::Rgba::from(p.accent), how_on);
    let painter = ui.painter();
    painter.rect_filled(rect, 9.0, Color32::from(fill));
    let x = egui::lerp(rect.left() + 9.0..=rect.right() - 9.0, how_on);
    painter.circle_filled(egui::pos2(x, rect.center().y + 0.5), 7.0, Color32::from_black_alpha(28));
    painter.circle_filled(egui::pos2(x, rect.center().y), 7.0, Color32::WHITE);
    focus_ring(ui, &resp, rect, 9.0);
    resp
}

/// A slider: a 4 px rail, the travelled part in orange, a small white knob.
/// `step` snaps the value; `decimals` formats the figure shown after it
/// (`None`: no figure). The response is the rail's (`changed`, and `released` for
/// when the value is to be saved).
pub fn slider<N: egui::emath::Numeric>(ui: &mut egui::Ui, value: &mut N, range: std::ops::RangeInclusive<N>, step: f64, decimals: Option<usize>) -> egui::Response {
    let p = palette(ui);
    let (lo, hi) = (range.start().to_f64(), range.end().to_f64());
    // One widget of fixed size (rail, then the figure), so it lays out the
    // same in left-to-right and right-to-left rows.
    let figure_w = if decimals.is_some() { 40.0 } else { 0.0 };
    let (whole, whole_resp) = ui.allocate_exact_size(egui::vec2(140.0 + figure_w, 24.0), egui::Sense::hover());
    let rect = egui::Rect::from_min_size(whole.min, egui::vec2(140.0, 24.0));
    let mut resp = ui.interact(rect, whole_resp.id.with("rail"), egui::Sense::click_and_drag());
    let (x0, x1) = (rect.left() + 8.0, rect.right() - 8.0);
    let mut v = value.to_f64();
    if let Some(pos) = resp.interact_pointer_pos().filter(|_| resp.dragged() || resp.clicked()) {
        let mut n = lo + (hi - lo) * (((pos.x - x0) / (x1 - x0)) as f64).clamp(0.0, 1.0);
        if step > 0.0 {
            n = lo + ((n - lo) / step).round() * step;
        }
        n = n.clamp(lo, hi);
        if n != v {
            v = n;
            *value = N::from_f64(n);
            resp.mark_changed();
        }
    }
    let frac = if hi > lo { ((v - lo) / (hi - lo)) as f32 } else { 0.0 }.clamp(0.0, 1.0);
    let x = x0 + (x1 - x0) * frac;
    let y = rect.center().y;
    let t = hover_t(ui, &resp).max(if resp.dragged() { 1.0 } else { 0.0 });
    let painter = ui.painter();
    painter.line_segment([egui::pos2(x0, y), egui::pos2(x1, y)], Stroke::new(4.0, p.border));
    painter.circle_filled(egui::pos2(x0, y), 2.0, p.accent);
    painter.circle_filled(egui::pos2(x1, y), 2.0, p.border);
    painter.line_segment([egui::pos2(x0, y), egui::pos2(x, y)], Stroke::new(4.0, p.accent));
    painter.circle_filled(egui::pos2(x, y + 1.0), 8.0, Color32::from_black_alpha(22));
    painter.circle_filled(egui::pos2(x, y), 7.5, Color32::WHITE);
    painter.circle_stroke(egui::pos2(x, y), 7.5, Stroke::new(1.0, mix(p.border_strong, p.accent, t)));
    if let Some(d) = decimals {
        painter.text(egui::pos2(whole.right(), y), egui::Align2::RIGHT_CENTER, format!("{v:.d$}"), FontId::proportional(13.0), p.muted_fg);
    }
    resp
}

/// Whether the owner has let go of a [`slider`]: after a drag, or after a click
/// on the rail, which sets the value just as well.
pub fn released(slider: &egui::Response) -> bool {
    slider.drag_stopped() || slider.clicked()
}

/// A settings row with a switch: the text on the left (it wraps), the
/// switch at the right edge. The whole row toggles.
pub fn toggle_row(ui: &mut egui::Ui, on: &mut bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    let p = palette(ui);
    let text: egui::WidgetText = text.into();
    let w = ui.available_width();
    let galley = text.into_galley(ui, Some(egui::TextWrapMode::Wrap), (w - 56.0).max(60.0), egui::TextStyle::Body);
    let h = (galley.size().y + 14.0).max(36.0);
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = hover_t(ui, &resp);
    let how_on = ui.ctx().animate_bool_responsive(resp.id.with("sw"), *on);
    let color = if ui.is_enabled() { mix(p.body, p.fg, t) } else { p.muted_fg };
    ui.painter().galley_with_override_text_color(egui::pos2(rect.left(), rect.center().y - galley.size().y / 2.0), galley, color);
    let sw = egui::Rect::from_min_size(egui::pos2(rect.right() - 32.0, rect.center().y - 9.0), egui::vec2(32.0, 18.0));
    let off = mix(p.border_strong, p.muted_fg, t * 0.25);
    let fill = egui::lerp(egui::Rgba::from(off)..=egui::Rgba::from(p.accent), how_on);
    let painter = ui.painter();
    painter.rect_filled(sw, 9.0, Color32::from(fill));
    let x = egui::lerp(sw.left() + 9.0..=sw.right() - 9.0, how_on);
    painter.circle_filled(egui::pos2(x, sw.center().y + 0.5), 7.0, Color32::from_black_alpha(28));
    painter.circle_filled(egui::pos2(x, sw.center().y), 7.0, Color32::WHITE);
    focus_ring(ui, &resp, sw, 9.0);
    resp
}

/// A settings row with a control: the label on the left, what `add` draws
/// at the right edge (it runs in a right-to-left row: add the rightmost
/// widget first, and use `segmented` rather than `seg_track`).
pub fn field_row<R>(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = palette(ui);
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 36.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.set_min_height(36.0);
        let r = add(ui);
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(label).color(p.body)).truncate());
        });
        r
    })
    .inner
}

/// A switch with its label (replaces egui's checkbox everywhere). The label
/// toggles too.
pub fn check(ui: &mut egui::Ui, on: &mut bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    let text: egui::WidgetText = text.into();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let mut r = switch(ui, on);
        if !text.is_empty() {
            let l = ui.add(egui::Label::new(text).wrap().sense(egui::Sense::click()));
            if l.clicked() {
                *on = !*on;
                r.mark_changed();
            }
            let changed = r.changed();
            let mut u = r.union(l);
            if changed {
                u.mark_changed();
            }
            r = u;
        }
        r
    })
    .inner
}

/// A two-state pill used where egui would draw a toggle button.
pub fn toggle_pill(ui: &mut egui::Ui, on: &mut bool, text: &str) -> egui::Response {
    let p = palette(ui);
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(13.0), p.fg);
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 22.0, 28.0), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = hover_t(ui, &resp);
    let how_on = ui.ctx().animate_bool_with_time(resp.id.with("on"), *on, 0.14);
    let fill = mix(mix(p.card, p.sidebar_hover, t), p.accent_soft, how_on);
    let stroke = mix(mix(p.border, p.border_strong, t), p.accent, how_on);
    let color = mix(p.muted_fg, p.fg, t.max(how_on));
    ui.painter().rect(rect, 8.0, fill, Stroke::new(1.0, stroke), egui::StrokeKind::Inside);
    ui.painter().galley_with_override_text_color(egui::pos2(rect.left() + 11.0, rect.center().y - galley.size().y / 2.0), galley, color);
    resp
}

/// A clean elevated card for one item of a list (a channel, a provider, a preset).
pub fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let r = egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(corner_radius())
        .inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 10 })
        .shadow(if dark { Shadow::NONE } else { Shadow { offset: [0, 1], blur: 2, spread: 0, color: p.shadow } })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner;
    ui.add_space(7.0);
    r
}

/// A config key as a label: `allowFrom` → "Allow from", `clientId` →
/// "Client ID", `channels.x.apiBase` → "API base".
pub fn humanize_key(key: &str) -> String {
    let last = key.rsplit('.').next().unwrap_or(key);
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = last.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let boundary = c == '_'
            || c == '-'
            || (c.is_uppercase() && i > 0 && (chars[i - 1].is_lowercase() || chars.get(i + 1).is_some_and(|n| n.is_lowercase())));
        if boundary && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        if c != '_' && c != '-' {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    const UPPER: &[&str] = &["id", "ids", "url", "api", "ip", "smtp", "imap", "tls", "ssl", "jid", "oauth", "qr", "dm", "dms", "http", "https", "aes", "uin"];
    words
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let lw = w.to_lowercase();
            if UPPER.contains(&lw.as_str()) {
                lw.to_uppercase()
            } else if i == 0 {
                let mut cs = lw.chars();
                cs.next().map(|f| f.to_uppercase().collect::<String>() + cs.as_str()).unwrap_or_default()
            } else {
                lw
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shadow darkens the page, whatever its colour.
    #[test]
    fn the_shadow_of_a_theme_does_not_shine() {
        let mut theme = punibot_core::theme::resolved_active().light;
        // The page behind a dialog, and how egui lays a colour over it.
        let page = [170.0f32, 171.0, 175.0];
        let lit = |c: Color32| -> f32 {
            let [r, g, b, a] = c.to_array();
            [r, g, b].iter().zip(page).map(|(over, under)| (*over as f32 + under * (1.0 - a as f32 / 255.0)).min(255.0)).sum()
        };
        // Tokyo Night in light mode, a white one, PUNI's own.
        for shadow in [[55, 96, 191, 20], [255, 255, 255, 0], [0, 0, 0, 16]] {
            theme.shadow = shadow;
            // (`dialog_frame` doubles it.)
            let drawn = lit(from_theme_palette(&theme).shadow.gamma_multiply(2.0));
            assert!(drawn <= page.iter().sum::<f32>(), "{shadow:?}: {drawn}");
        }
        assert_eq!(from_theme_palette(&theme).shadow, LIGHT.shadow);
    }

    /// Whether the value is to be saved after each of these frames, and the value.
    fn slid(frames: Vec<Vec<egui::Event>>) -> (Vec<bool>, f32) {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        install(&ctx);
        let mut value = 1.0f32;
        let mut done = Vec::new();
        for events in frames {
            let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0))), events, ..Default::default() };
            let mut drawn = ctx.run_ui(input, |ui| {
                let resp = slider(ui, &mut value, 0.8..=1.6, 0.05, None);
                done.push(released(&resp));
            });
            drawn.textures_delta.clear();
        }
        (done, value)
    }

    #[test]
    fn a_click_on_a_slider_counts_like_a_drag() {
        let at = |x: f32| egui::pos2(x, 12.0);
        let button = |x: f32, pressed: bool| egui::Event::PointerButton { pos: at(x), button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let to = |x: f32| egui::Event::PointerMoved(at(x));
        let (done, value) = slid(vec![vec![], vec![to(110.0)], vec![button(110.0, true)], vec![button(110.0, false)], vec![]]);
        assert_eq!(done, [false, false, false, true, false]);
        assert!(value > 1.3, "{value}");
        // While it is dragged nothing is saved yet.
        let (done, value) = slid(vec![vec![], vec![to(30.0)], vec![button(30.0, true)], vec![to(60.0)], vec![to(120.0)], vec![button(120.0, false)], vec![]]);
        assert_eq!(done, [false, false, false, false, false, true, false]);
        assert!(value > 1.3, "{value}");
        let (done, value) = slid(vec![vec![], vec![to(110.0)], vec![to(300.0)], vec![button(300.0, true)], vec![button(300.0, false)]]);
        assert!(!done.contains(&true) && value == 1.0, "a click beside it");
    }

    #[test]
    fn keys_read_as_words() {
        assert_eq!(humanize_key("allowFrom"), "Allow from");
        assert_eq!(humanize_key("clientId"), "Client ID");
        assert_eq!(humanize_key("useProxy"), "Use proxy");
        assert_eq!(humanize_key("channels.x.apiBase"), "API base");
        assert_eq!(humanize_key("token"), "Token");
        assert_eq!(humanize_key("smtp_host"), "SMTP host");
    }
}

/// A row of a drop-down or popup menu: a soft fill on hover only, and a
/// check mark on the right for the chosen one (no grey block).
pub fn menu_item(ui: &mut egui::Ui, selected: bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    let p = palette(ui);
    let text: egui::WidgetText = text.into();
    let wrap_w = (ui.available_width() - 44.0).max(40.0);
    let galley = text.into_galley(ui, Some(egui::TextWrapMode::Truncate), wrap_w, egui::TextStyle::Button);
    // As wide as the menu already is (its min width, or the drop-down's),
    // never stretched to the whole window.
    let avail = ui.available_width();
    let width = if avail <= 600.0 { avail } else { ui.min_rect().width() }.max(galley.size().x + 44.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 30.0), egui::Sense::click());
    let t = hover_t(ui, &resp);
    if t > 0.0 {
        ui.painter().rect_filled(rect, 7.0, mix(Color32::TRANSPARENT, p.sidebar_hover, t));
    }
    let color = if selected { p.fg } else { mix(p.body, p.fg, t) };
    ui.painter().galley_with_override_text_color(egui::pos2(rect.left() + 10.0, rect.center().y - galley.size().y / 2.0), galley, color);
    if selected {
        icons::paint(ui.painter(), egui::Rect::from_center_size(egui::pos2(rect.right() - 16.0, rect.center().y), egui::vec2(16.0, 16.0)), Icon::CHECK, p.accent);
    }
    focus_ring(ui, &resp, rect, 7.0);
    resp
}

/// `selectable_value` for menus: sets `current` to `value` when clicked.
pub fn menu_value<V: PartialEq>(ui: &mut egui::Ui, current: &mut V, value: V, text: impl Into<egui::WidgetText>) -> egui::Response {
    let selected = *current == value;
    let mut resp = menu_item(ui, selected, text);
    if resp.clicked() && !selected {
        *current = value;
        resp.mark_changed();
    }
    resp
}

/// The track of a segmented control (the old WebUI's "Tools | Skills |
/// Channels"): a light grey rounded bar holding `seg_chip`s.
pub fn seg_track<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = palette(ui);
    egui::Frame::new()
        .fill(p.secondary)
        .corner_radius(8)
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                add(ui)
            })
            .inner
        })
        .inner
}

/// One option of a segmented control: the chosen one is a raised white chip.
pub fn seg_chip(ui: &mut egui::Ui, selected: bool, text: &str) -> egui::Response {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let font = if selected { FontId::new(13.0, sb()) } else { FontId::proportional(13.0) };
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, p.fg);
    // As wide as the label in semibold either way, so choosing it moves nothing.
    let wide = ui.painter().layout_no_wrap(text.to_string(), FontId::new(13.0, sb()), p.fg).size().x;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(wide + 24.0, 26.0), egui::Sense::click());
    let t = hover_t(ui, &resp);
    // 5: the track's 8 less its 3 px inset, so the corners are concentric.
    if selected {
        let fill = if dark { p.border_strong } else { p.card };
        ui.painter().add(Shadow { offset: [0, 1], blur: 2, spread: 0, color: Color32::from_black_alpha(if dark { 60 } else { 16 }) }.as_shape(rect, 5));
        ui.painter().rect_filled(rect, 5.0, fill);
    } else if t > 0.0 {
        ui.painter().rect_filled(rect, 5.0, mix(Color32::TRANSPARENT, p.sidebar_hover, t));
    }
    let color = if selected { p.fg } else { mix(p.muted_fg, p.fg, t) };
    ui.painter().galley_with_override_text_color(egui::pos2(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0), galley, color);
    focus_ring(ui, &resp, rect, 5.0);
    resp
}

/// A small grey count next to a section title.
pub fn count_badge(ui: &mut egui::Ui, n: usize) {
    let p = palette(ui);
    let galley = ui.painter().layout_no_wrap(n.to_string(), FontId::new(11.5, sb()), p.muted_fg);
    let (rect, _) = ui.allocate_exact_size(egui::vec2((galley.size().x + 12.0).max(20.0), 18.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 9.0, p.secondary);
    ui.painter().galley(egui::pos2(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0), galley, p.muted_fg);
}

/// A settings-style section: an elevated card with a title row (title, count,
/// controls on the right), a muted help line and the body.
pub fn section<R>(
    ui: &mut egui::Ui,
    title: &str,
    count: Option<usize>,
    help: Option<&str>,
    right: impl FnOnce(&mut egui::Ui),
    body: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let p = palette(ui);
    let r = egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(corner_radius())
        .inner_margin(Margin { left: 20, right: 20, top: 14, bottom: 16 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.set_min_height(28.0);
                ui.label(strong(title, 15.0).color(p.fg));
                if let Some(n) = count {
                    count_badge(ui, n);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), right);
            });
            if let Some(h) = help {
                ui.add(egui::Label::new(RichText::new(h).size(12.5).color(p.muted_fg)).wrap());
            }
            ui.add_space(6.0);
            body(ui)
        })
        .inner;
    ui.add_space(12.0);
    r
}

/// The width of a field that wants `want` points: what is left of the row when
/// that is less, so that it never pushes its card over the edge. Put the buttons
/// beside it into a `horizontal_wrapped` row: they go below it then.
pub fn fit(ui: &egui::Ui, want: f32) -> f32 {
    ui.available_width().clamp(90.0_f32.min(want), want)
}

/// An empty list: an icon in a concentric soft ring and one line of text.
pub fn empty_state(ui: &mut egui::Ui, icon: Icon, text: &str) {
    let p = palette(ui);
    ui.vertical_centered(|ui| {
        ui.add_space(12.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 22.0, p.secondary);
        ui.painter().circle_stroke(rect.center(), 22.0, Stroke::new(1.0, p.border));
        icons::paint(ui.painter(), egui::Rect::from_center_size(rect.center(), egui::vec2(18.0, 18.0)), icon, p.muted_fg);
        ui.add_space(8.0);
        ui.label(RichText::new(text).size(13.0).color(p.muted_fg));
        ui.add_space(12.0);
    });
}

/// Compact pill status badge (e.g. "Connected", "Paused", "+12", "Built-in").
pub fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(11.5), fg);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 16.0, 20.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 10.0, bg);
    ui.painter().galley(egui::pos2(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0), galley, fg);
    resp
}

/// A one-line text field. Use it instead of `egui::TextEdit::singleline`:
/// egui's theme puts the text at the top of the field's inner area, which
/// leaves it about a pixel high in a 32 px field; this one centres it.
pub fn line_edit(text: &mut dyn egui::TextBuffer) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).align(egui::Align2::LEFT_CENTER)
}

/// The search field used on every page: 32 px tall like the other inputs,
/// a leading search icon, the text centred on the row, and a clear button
/// once there is text. The border turns orange while it has the focus.
pub fn search_input(ui: &mut egui::Ui, id: &str, text: &mut String, hint: &str, width: f32) -> egui::Response {
    let p = palette(ui);
    let egui_id = egui::Id::unique(id);
    let focus = ui.ctx().animate_bool_with_time(egui_id.with("focus"), ui.ctx().memory(|m| m.has_focus(egui_id)), 0.14);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width.max(80.0), 32.0), egui::Sense::hover());
    ui.painter().rect(rect, 8.0, p.card, Stroke::new(1.0, mix(p.border_strong, p.accent, focus)), egui::StrokeKind::Inside);
    let inner = egui::Rect::from_min_max(egui::pos2(rect.left() + 10.0, rect.top()), egui::pos2(rect.right() - 6.0, rect.bottom()));
    let mut cleared = false;
    // A child that does not move the parent's cursor: the field's own rect
    // is what the row was given.
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::left_to_right(egui::Align::Center)));
    {
        let ui = &mut child;
        ui.spacing_mut().item_spacing.x = 6.0;
        icons::show(ui, Icon::SEARCH, 15.0, mix(p.muted_fg, p.fg, focus));
        let clear_w = if text.is_empty() { 0.0 } else { 26.0 };
        let edit_w = (ui.available_width() - clear_w).max(40.0);
        let mut edit_resp = ui.add(
            egui::TextEdit::singleline(text)
                .id(egui_id)
                .hint_text(hint)
                .frame(egui::Frame::NONE)
                .margin(Margin::ZERO)
                .align(egui::Align2::LEFT_CENTER)
                .desired_width(edit_w),
        );
        if !text.is_empty() {
            let (cr, cresp) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
            let t = hover_t(ui, &cresp);
            ui.painter().circle_filled(cr.center(), 10.0, mix(Color32::TRANSPARENT, p.sidebar_hover, t));
            icons::paint(ui.painter(), egui::Rect::from_center_size(cr.center(), egui::vec2(12.0, 12.0)), Icon::X, mix(p.muted_fg, p.fg, t));
            if cresp.clicked() {
                text.clear();
                cleared = true;
                ui.ctx().memory_mut(|m| m.request_focus(egui_id));
            }
        }
        if cleared {
            edit_resp.mark_changed();
        }
        edit_resp
    }
}

/// The top of every page: a large serif title, a muted line under it and
/// the page's controls on the right. No icon tile and no rule: the type
/// and the space under it do the separating.
pub fn page_header(
    ui: &mut egui::Ui,
    _icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    right: impl FnOnce(&mut egui::Ui),
) {
    let p = palette(ui);
    // The buttons first: the subtitle takes what is left of the row and wraps
    // there, instead of running under them.
    let words = |ui: &mut egui::Ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(display_text(title, 26.0).color(p.fg));
        if let Some(sub) = subtitle {
            ui.add(egui::Label::new(RichText::new(sub).size(13.5).color(p.muted_fg)).wrap());
        }
    };
    let beside = ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
        right(ui);
        let room = ui.available_width() >= 200.0;
        if room {
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), words);
        }
        room
    });
    // Buttons that fill the row stand above.
    if !beside.inner {
        ui.scope(words);
    }
    ui.add_space(22.0);
}

/// Elevated metric card with a small tinted icon chip, bold figure and subtitle.
#[allow(clippy::too_many_arguments)]
pub fn kpi_card(
    ui: &mut egui::Ui,
    width: f32,
    icon: Icon,
    label: &str,
    value: &str,
    sub: &str,
    tint: Color32,
    exact_tip: Option<&str>,
) {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let resp = egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(corner_radius())
        .inner_margin(Margin::same(16))
        .shadow(if dark { Shadow::NONE } else { Shadow { offset: [0, 1], blur: 2, spread: 0, color: p.shadow } })
        .show(ui, |ui| {
            // A column of its own: the card is usually added to a horizontal row.
            ui.vertical(|ui| {
                ui.set_width((width - 34.0).max(60.0));
                ui.horizontal(|ui| {
                    let (chip, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                    ui.painter().rect_filled(chip, 7.0, tint.gamma_multiply(if dark { 0.18 } else { 0.12 }));
                    icons::paint(ui.painter(), egui::Rect::from_center_size(chip.center(), egui::vec2(14.0, 14.0)), icon, tint);
                    ui.add(egui::Label::new(RichText::new(label).size(12.5).color(p.muted_fg)).truncate());
                });
                ui.add_space(6.0);
                ui.label(strong(value, 22.0).color(p.fg));
                ui.add_space(2.0);
                ui.add(egui::Label::new(RichText::new(sub).size(12.0).color(p.muted_fg)).truncate());
            });
        })
        .response;
    if let Some(tip) = exact_tip {
        resp.on_hover_text(tip);
    }
}

/// Whether to move things (Windows' Settings → Accessibility → Visual
/// effects → Animation effects); the app reads it every few seconds.
/// Colour fades stay either way: they change no place or size.
static MOTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn motion() -> bool {
    MOTION.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_motion(on: bool) {
    MOTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// A label with a soft light passing over it, the way Claude, ChatGPT,
/// Codex and Cursor mark work in progress. The light moves at a steady 150
/// points a second whatever the label's length (so long and short labels
/// keep one pace), fades out at its edges on a cosine, then the label rests
/// for 1.4 s: a sign of life, not a strobe. Every shimmer shares one clock,
/// so two on screen move together. Returns the text and when it next needs
/// drawing. With animations off the label stands still in a darker ink.
pub fn shimmer_job(ui: &egui::Ui, label: &str, font: FontId, base: Color32, peak: Color32) -> (egui::text::LayoutJob, std::time::Duration) {
    const SPEED: f32 = 150.0;
    const REST: f32 = 1.4;
    let mut job = egui::text::LayoutJob::default();
    // One section per character in every state: the light, the rest and
    // the still label are shaped alike, so the text never shifts between them.
    let plain = |job: &mut egui::text::LayoutJob, color: Color32| {
        for ch in label.chars() {
            let mut buf = [0u8; 4];
            job.append(ch.encode_utf8(&mut buf), 0.0, egui::TextFormat { font_id: font.clone(), color, ..Default::default() });
        }
    };
    if !motion() {
        plain(&mut job, mix(base, peak, 0.6));
        return (job, std::time::Duration::from_secs(3600));
    }
    // Where each character sits, from one plain layout of the label.
    let galley = ui.painter().layout_no_wrap(label.to_string(), font.clone(), base);
    let xs: Vec<f32> = galley.rows.iter().flat_map(|r| r.glyphs.iter().map(|g| g.pos.x + g.advance_width / 2.0)).collect();
    let width = galley.size().x;
    let half = (width * 0.25).max(28.0);
    let sweep = (width + 2.0 * half) / SPEED;
    let phase = (ui.input(|i| i.time) % (sweep + REST) as f64) as f32;
    if phase >= sweep || xs.len() != label.chars().count() {
        plain(&mut job, base);
        return (job, std::time::Duration::from_secs_f32((sweep + REST - phase).max(0.03)));
    }
    let pos = -half + phase * SPEED;
    for (ch, x) in label.chars().zip(xs) {
        let k = 0.5 * (1.0 + (std::f32::consts::PI * ((x - pos).abs() / half).min(1.0)).cos());
        let mut buf = [0u8; 4];
        job.append(ch.encode_utf8(&mut buf), 0.0, egui::TextFormat { font_id: font.clone(), color: mix(base, peak, 0.85 * k), ..Default::default() });
    }
    (job, std::time::Duration::from_millis(33))
}

/// Work in progress where nothing else says it: a small orange dot, a
/// label with the passing light (`shimmer_job`), then `detail` (how long it
/// has been) in a quieter grey. No box around it: it is a status, not a
/// control, and only the light moves.
pub fn thinking(ui: &mut egui::Ui, label: &str, detail: Option<&str>) {
    let p = palette(ui);
    let (mut job, next) = shimmer_job(ui, label, FontId::proportional(13.5), p.muted_fg, p.fg);
    if let Some(d) = detail.filter(|d| !d.is_empty()) {
        job.append(d, 8.0, egui::TextFormat { font_id: FontId::proportional(12.5), color: p.muted_fg.gamma_multiply(0.8), ..Default::default() });
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 18.0), egui::Sense::hover());
        ui.painter().circle_filled(dot.center(), 3.5, p.accent);
        ui.add(egui::Label::new(job).selectable(false));
    });
    ui.ctx().request_repaint_after(next);
}

/// The time of an animation that moves, resizes or turns something: none
/// when Windows' animations are off. Colour and opacity fades keep theirs.
pub fn spatial_time(secs: f32) -> f32 {
    if motion() {
        secs
    } else {
        0.0
    }
}

/// Soft edges on a scrolled list, only where there is more to see that
/// way: a solid outer lip eases smoothly into the content so scrolled text
/// glides under the header and composer instead of being cut cleanly.
pub fn edge_fades<R>(painter: &egui::Painter, out: &egui::scroll_area::ScrollAreaOutput<R>, color: Color32, height: f32) {
    let r = out.inner_rect;
    let off = out.state.clamped_offset().y;
    let more_below = out.content_size.y - off - r.height() > 1.0;
    let fade = |top: bool| {
        let h = height.min(r.height() / 3.0);
        let lip = 4.0_f32.min(h * 0.4);
        let (solid, clear) = (color, color.gamma_multiply(0.0));
        let (y0, y1, y2, c0, c1, c2) = if top {
            (r.min.y, r.min.y + lip, r.min.y + h, solid, solid, clear)
        } else {
            (r.max.y - h, r.max.y - lip, r.max.y, clear, solid, solid)
        };
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(egui::pos2(r.min.x, y0), c0);
        mesh.colored_vertex(egui::pos2(r.max.x, y0), c0);
        mesh.colored_vertex(egui::pos2(r.min.x, y1), c1);
        mesh.colored_vertex(egui::pos2(r.max.x, y1), c1);
        mesh.colored_vertex(egui::pos2(r.min.x, y2), c2);
        mesh.colored_vertex(egui::pos2(r.max.x, y2), c2);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 2, 3);
        mesh.add_triangle(2, 3, 4);
        mesh.add_triangle(3, 4, 5);
        painter.add(mesh);
    };
    if off > 1.0 {
        fade(true);
    }
    if more_below {
        fade(false);
    }
}

/// Shadows of something that floats over the page (the composer, menus,
/// dialogs, the jump button): a tight contact shadow for the edge and a
/// soft ambient one for the lift, both a warm near-black instead of grey
/// pure black. Dark mode lets the lighter fill and the border do the work.
pub fn float_shadows(p: &Palette) -> [Shadow; 2] {
    let dark = if is_custom_theme() { color_luma(p.bg) < 128 } else { p.bg == DARK.bg };
    let ink = |a: u8| Color32::from_rgba_unmultiplied(0x1F, 0x1E, 0x1D, a);
    if dark {
        [Shadow { offset: [0, 1], blur: 2, spread: 0, color: ink(90) }, Shadow { offset: [0, 6], blur: 18, spread: 0, color: ink(70) }]
    } else {
        [Shadow { offset: [0, 1], blur: 2, spread: 0, color: ink(16) }, Shadow { offset: [0, 6], blur: 18, spread: 0, color: ink(12) }]
    }
}

/// Repaint when the shown second changes (for a clock of whole seconds).
pub fn repaint_next_second(ctx: &egui::Context, elapsed: std::time::Duration) {
    ctx.request_repaint_after(std::time::Duration::from_secs(1) - std::time::Duration::from_nanos(elapsed.subsec_nanos() as u64));
}

/// A whole segmented control as one widget of fixed size, so it lays out
/// the same in left-to-right and right-to-left rows. Returns the option
/// clicked.
pub fn segmented(ui: &mut egui::Ui, id_salt: impl egui::AsIdSalt, options: &[&str], selected: usize) -> Option<usize> {
    let p = palette(ui);
    let dark = ui.visuals().dark_mode;
    let galleys: Vec<_> = options
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let font = if i == selected { FontId::new(13.0, sb()) } else { FontId::proportional(13.0) };
            ui.painter().layout_no_wrap(o.to_string(), font, p.fg)
        })
        .collect();
    // Every option is as wide as its label in semibold, whichever is chosen,
    // so the control keeps its size and the chip lands where the eye expects.
    let widths: Vec<f32> = options.iter().map(|o| ui.painter().layout_no_wrap(o.to_string(), FontId::new(13.0, sb()), p.fg).size().x + 24.0).collect();
    let total = widths.iter().sum::<f32>() + 2.0 * (options.len().saturating_sub(1)) as f32 + 6.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(total, 32.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 8.0, p.secondary);
    let base = ui.make_persistent_id(id_salt);
    // The raised chip slides to the chosen option.
    let sel_left = rect.left() + 3.0 + widths.iter().take(selected).map(|w| w + 2.0).sum::<f32>();
    let sel_w = widths.get(selected).copied().unwrap_or(0.0);
    let ax = ui.ctx().animate_value_with_time(base.with("x"), sel_left - rect.left(), spatial_time(0.16)) + rect.left();
    let aw = ui.ctx().animate_value_with_time(base.with("w"), sel_w, spatial_time(0.16));
    if sel_w > 0.0 {
        let chip = egui::Rect::from_min_size(egui::pos2(ax, rect.top() + 3.0), egui::vec2(aw, 26.0));
        let fill = if dark { p.border_strong } else { p.card };
        ui.painter().add(Shadow { offset: [0, 1], blur: 2, spread: 0, color: Color32::from_black_alpha(if dark { 60 } else { 16 }) }.as_shape(chip, 5));
        ui.painter().rect_filled(chip, 5.0, fill);
    }
    let mut x = rect.left() + 3.0;
    let mut clicked = None;
    for (i, (g, w)) in galleys.into_iter().zip(widths).enumerate() {
        let chip = egui::Rect::from_min_size(egui::pos2(x, rect.top() + 3.0), egui::vec2(w, 26.0));
        let resp = ui.interact(chip, base.with(i), egui::Sense::click());
        focus_ring(ui, &resp, chip, 5.0);
        let t = hover_t(ui, &resp);
        if i != selected && t > 0.0 {
            ui.painter().rect_filled(chip, 5.0, mix(Color32::TRANSPARENT, p.sidebar_hover, t));
        }
        let color = if i == selected { p.fg } else { mix(p.muted_fg, p.fg, t) };
        ui.painter().galley_with_override_text_color(egui::pos2(chip.center().x - g.size().x / 2.0, chip.center().y - g.size().y / 2.0), g, color);
        if resp.clicked() && i != selected {
            clicked = Some(i);
        }
        x += w + 2.0;
    }
    clicked
}
