//! Mascot facade for `punibot-app`:
//! - Desktop Pet mode (`prefs.mascot_desktop_mode`): supervises isolated `PUNI.exe mascot`
//!   DX12 DirectComposition overlay (`crate::mascot_host::MascotHost`).
//! - In-App Docked mode (`!prefs.mascot_desktop_mode`): renders `punibot_mascot::MascotCore`
//!   directly in the bottom-right corner of the main egui window.

use crate::i18n::{Lang, Tr};
use crate::mascot_host::MascotHost;
use crate::prefs::Prefs;
use crate::style;
use eframe::egui::{
    self, Color32, FontId, Margin, Pos2, Rect, RichText, Sense, Shadow, Stroke, TextureHandle,
    TextureOptions, Vec2,
};
pub use punibot_mascot::MascotInput;
use punibot_mascot::{
    clamp, lerp, LoadedRigData, Mood, Move, MascotCore, MascotPhrases, MascotState, Outfit, ParticleKind,
    BASE_HEIGHT_PT, SCALE_MAX, SCALE_MIN,
};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const CORNER_MARGIN: Vec2 = Vec2::new(18.0, 22.0);

#[inline]
fn color32_srgb_premul(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    let aa = a as u16;
    let pr = ((r as u16 * aa + 127) / 255) as u8;
    let pg = ((g as u16 * aa + 127) / 255) as u8;
    let pb = ((b as u16 * aa + 127) / 255) as u8;
    Color32::from_rgba_premultiplied(pr, pg, pb, a)
}

fn color_image_srgb_premul(size: [usize; 2], rgba: &[u8]) -> egui::ColorImage {
    let pixels = rgba
        .chunks_exact(4)
        .map(|p| color32_srgb_premul(p[0], p[1], p[2], p[3]))
        .collect();
    egui::ColorImage::new(size, pixels)
}

pub struct MascotOutput {
    pub prefs_changed: bool,
}

struct InAppRig {
    core: MascotCore,
    textures: Vec<TextureHandle>,
    outfit: Outfit,
    /// The clothes being prepared on another thread, and for which outfit.
    changing: Option<(Outfit, mpsc::Receiver<Option<Clothes>>)>,
}

/// An outfit's rig and its pictures, ready to upload.
type Clothes = (LoadedRigData, Vec<egui::ColorImage>);

/// Decodes an outfit (slow: off the UI thread when she is already on screen).
fn prepare_clothes(outfit: Outfit) -> Option<Clothes> {
    let mut data = LoadedRigData::decode(outfit)?;
    let images = data
        .layers
        .iter_mut()
        .map(|dl| color_image_srgb_premul([dl.width as usize, dl.height as usize], &std::mem::take(&mut dl.rgba)))
        .collect();
    Some((data, images))
}

impl InAppRig {
    fn textures(ctx: &egui::Context, data: &LoadedRigData, images: Vec<egui::ColorImage>) -> Vec<TextureHandle> {
        // The layers are drawn several times smaller than their pixels:
        // mipmaps keep the edges smooth instead of sparkling.
        let options = TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..TextureOptions::LINEAR };
        data.layers
            .iter()
            .zip(images)
            .map(|(dl, image)| ctx.load_texture(format!("mascot-uhd-{}", dl.geometry.id), image, options))
            .collect()
    }

    fn load(ctx: &egui::Context, outfit: Outfit) -> Option<Self> {
        let (data, images) = prepare_clothes(outfit)?;
        let textures = Self::textures(ctx, &data, images);
        Some(Self { core: MascotCore::from_decoded(data), textures, outfit, changing: None })
    }

    /// Changes clothes, keeping what she is doing; she goes on moving while
    /// they are prepared.
    fn wear(&mut self, ctx: &egui::Context, outfit: Outfit) {
        if let Some((next, rx)) = &self.changing {
            let next = *next;
            match rx.try_recv() {
                Ok(Some((data, images))) => {
                    self.textures = Self::textures(ctx, &data, images);
                    self.core.wear(data);
                    self.outfit = next;
                    self.changing = None;
                }
                Err(mpsc::TryRecvError::Empty) => return,
                _ => self.changing = None,
            }
        }
        if outfit == self.outfit {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        let started = std::thread::Builder::new().name("puni-mascot-clothes".into()).spawn(move || {
            let _ = tx.send(prepare_clothes(outfit));
            wake.request_repaint();
        });
        self.changing = started.is_ok().then_some((outfit, rx));
    }
}

pub struct Mascot {
    host: MascotHost,
    in_app: Option<InAppRig>,
    in_app_drag_offset: Vec2,
    in_app_dragging: bool,
    last_drag_pos: Option<Pos2>,
    /// Voice state from the app (spoken reply playing, its loudness, microphone on).
    speaking: bool,
    speech_level: f32,
    listening: bool,
    /// The in-app mascot was clicked while she spoke.
    hushed: bool,
}

impl Mascot {
    pub fn new() -> Self {
        Self {
            host: MascotHost::default(),
            in_app: None,
            in_app_drag_offset: Vec2::ZERO,
            in_app_dragging: false,
            last_drag_pos: None,
            speaking: false,
            speech_level: 0.0,
            listening: false,
            hushed: false,
        }
    }

    /// Her lines where only the texts are at hand. (No word of theirs tells the
    /// language: a pack may translate every one. Core is told it in each frame.)
    fn phrases(_: &Tr) -> &'static MascotPhrases {
        if punibot_core::island::ui_vi() { &MascotPhrases::VI } else { &MascotPhrases::EN }
    }

    fn phrases_for_lang(lang: &Lang) -> &'static MascotPhrases {
        if lang.is_vi() { &MascotPhrases::VI } else { &MascotPhrases::EN }
    }

    pub fn stop_pet(&mut self) {
        self.host.stop();
    }

    /// Runs every frame in `PunibotApp::logic` so the Desktop Pet stays alive even in tray.
    pub fn tick_background(
        &mut self,
        ctx: &egui::Context,
        prefs: &mut Prefs,
        dark: bool,
        running: bool,
        streaming: bool,
        typing: bool,
    ) -> bool {
        if !prefs.mascot_enabled || !prefs.mascot_desktop_mode {
            self.host.stop();
            if !prefs.mascot_enabled {
                self.in_app = None;
                self.in_app_dragging = false;
            }
            return false;
        }
        // Desktop Pet mode active: free In-App GPU textures if any and poll DX12 child.
        self.in_app = None;
        self.host.poll_and_sync(ctx, prefs, dark, running, streaming, typing)
    }

    pub fn on_user_message(&mut self) {
        self.host.send_user_message();
        if let Some(ia) = &mut self.in_app {
            ia.core.on_user_message();
        }
    }

    /// The AI feels this about the words she is saying now.
    pub fn feel(&mut self, mood: &str, gesture: Option<&str>) {
        self.host.send_feel(mood, gesture);
        if let (Some(ia), Some(m)) = (&mut self.in_app, Mood::from_name(mood)) {
            ia.core.feel(m, gesture.and_then(Move::from_name));
        }
    }

    /// "Hey PUNI" was heard.
    pub fn called(&mut self) {
        self.host.send_called();
        if let Some(ia) = &mut self.in_app {
            ia.core.called();
        }
    }

    pub fn on_stream_chunk(&mut self, chunk: &str) {
        self.host.send_stream_chunk(chunk);
        if let Some(ia) = &mut self.in_app {
            ia.core.on_stream_chunk(chunk);
        }
    }

    pub fn on_tool_activity(&mut self, tool_name: &str) {
        self.host.send_tool(tool_name);
        if let Some(ia) = &mut self.in_app {
            ia.core.on_tool_activity(tool_name);
        }
    }

    pub fn on_turn_done(&mut self) {
        self.host.send_turn_done();
        if let Some(ia) = &mut self.in_app {
            ia.core.on_turn_done();
        }
    }

    pub fn on_turn_error(&mut self, error: &str, t: &Tr) {
        self.host.send_turn_error(error);
        if let Some(ia) = &mut self.in_app {
            ia.core.on_turn_error(error, Self::phrases(t));
        }
    }

    /// The voice state every frame: a spoken reply playing (and its loudness), the microphone on.
    pub fn set_voice(&mut self, speaking: bool, level: f32, listening: bool, t: &Tr) {
        if listening && !self.listening {
            if let Some(ia) = &mut self.in_app {
                ia.core.show_text(Self::phrases(t).listening, 2.4);
            }
        }
        self.speaking = speaking;
        self.speech_level = level;
        self.listening = listening;
        self.host.send_speech(speaking, level, listening);
    }

    /// Shows the part of a spoken reply that just started in the speech bubble.
    pub fn caption(&mut self, text: &str) {
        self.host.send_caption(text);
        if let Some(ia) = &mut self.in_app {
            ia.core.show_caption(text);
        }
    }

    /// Lines the mascot said (in the app or on the desktop) since the last call.
    pub fn take_said(&mut self) -> Vec<String> {
        let mut out = self.host.take_said();
        if let Some(ia) = &mut self.in_app {
            out.extend(ia.core.take_said());
        }
        out
    }

    /// She (either mascot) was clicked to be quiet since the last call.
    pub fn take_hushed(&mut self) -> bool {
        self.host.take_hushed() | std::mem::take(&mut self.hushed)
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        t: &Tr,
        prefs: &mut Prefs,
        input: MascotInput,
    ) -> MascotOutput {
        let mut out = MascotOutput { prefs_changed: false };
        if !prefs.mascot_enabled || prefs.mascot_desktop_mode {
            return out;
        }
        let mut input = input;
        input.speaking = self.speaking;
        input.speech_level = self.speech_level;
        input.listening = self.listening;

        let outfit = Outfit::from_id(&prefs.mascot_outfit);
        if self.in_app.is_none() {
            self.in_app = InAppRig::load(ctx, outfit);
        }
        let Some(ia) = &mut self.in_app else {
            return out;
        };
        ia.wear(ctx, outfit);
        let phrases = Self::phrases_for_lang(&prefs.language);

        let screen = ctx.viewport_rect();
        let scale = prefs.mascot_scale.clamp(SCALE_MIN, SCALE_MAX);
        let height = BASE_HEIGHT_PT * scale;
        let aspect = ia.core.manifest.aspect;
        let width = height * aspect;
        let base_top_left = Pos2::new(
            screen.right() - width - CORNER_MARGIN.x,
            screen.bottom() - height - CORNER_MARGIN.y,
        );
        let mut top_left = base_top_left + self.in_app_drag_offset;
        top_left.x = top_left.x.clamp(screen.left() + 8.0, (screen.right() - width - 6.0).max(8.0));
        top_left.y = top_left.y.clamp(screen.top() + 44.0, (screen.bottom() - height - 6.0).max(44.0));
        self.in_app_drag_offset = top_left - base_top_left;
        let rect = Rect::from_min_size(top_left, Vec2::new(width, height));

        let pointer = ctx.pointer_hover_pos().or_else(|| ctx.input(|i| i.pointer.latest_pos()));
        let cursor_gaze = pointer.map(|p| {
            let eye_center = Pos2::new(rect.center().x, rect.top() + rect.height() * 0.21);
            let rel = (p - eye_center)
                / Vec2::new(screen.width().max(320.0) * 0.38, screen.height().max(320.0) * 0.38);
            (clamp(rel.x, -1.0, 1.0), clamp(-rel.y, -1.0, 1.0))
        });

        let hovered_anywhere = pointer.is_some_and(|p| rect.expand(12.0).contains(p));
        let period = ia.core.tick(input, cursor_gaze, hovered_anywhere, self.in_app_dragging, phrases);

        // Over the pages, under menus (a foreground layer painted directly would
        // cover the mascot's own right-click menu).
        let layer_id = egui::LayerId::new(egui::Order::Middle, egui::Id::unique("puni_mascot_stage"));
        let painter = ctx.layer_painter(layer_id);

        let foot_center = Pos2::new(rect.center().x, rect.bottom() - height * 0.015);
        let shadow_alpha = if matches!(ia.core.state, MascotState::Dragging) { 18 } else { 42 };
        painter.add(egui::Shape::ellipse_filled(
            foot_center,
            Vec2::new(width * 0.24, 5.5 * scale),
            Color32::from_rgba_unmultiplied(12, 8, 6, shadow_alpha),
        ));

        draw_in_app_character(&ia.core, &ia.textures, &painter, rect);
        draw_in_app_particles(&ia.core, &painter, rect);

        let resp = egui::Area::new(egui::Id::unique("puni_mascot_hit"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                let (_, resp) = ui.allocate_exact_size(rect.size(), Sense::click_and_drag());
                resp
            })
            .inner;

        if resp.hovered() {
            let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
            if scroll_y.abs() > 0.1 {
                let next_sc = (prefs.mascot_scale + scroll_y * 0.0022).clamp(SCALE_MIN, SCALE_MAX);
                if (next_sc - prefs.mascot_scale).abs() > 0.002 {
                    prefs.mascot_scale = next_sc;
                    out.prefs_changed = true;
                }
            }
        }

        if resp.drag_started_by(egui::PointerButton::Primary) {
            self.in_app_dragging = true;
            self.last_drag_pos = pointer;
            ia.core.begin_drag();
        }
        if self.in_app_dragging {
            if resp.dragged_by(egui::PointerButton::Primary) {
                let dlt = resp.drag_delta();
                self.in_app_drag_offset += dlt;
                let dt = ctx.input(|i| i.unstable_dt).clamp(0.005, 0.05);
                let blend = 1.0 - (-dt * 18.0).exp();
                ia.core.drag_vel[0] = lerp(ia.core.drag_vel[0], clamp(dlt.x / dt, -2200.0, 2200.0), blend);
                ia.core.drag_vel[1] = lerp(ia.core.drag_vel[1], clamp(dlt.y / dt, -2200.0, 2200.0), blend);
                let _ = self.last_drag_pos.replace(pointer.unwrap_or(rect.center()));
            } else {
                self.in_app_dragging = false;
                self.last_drag_pos = None;
                ia.core.finish_drag(phrases);
            }
        }

        if resp.hovered() && !self.in_app_dragging {
            let norm = pointer.map(|p| [
                (p.x - rect.left()) / rect.width().max(1.0),
                (p.y - rect.top()) / rect.height().max(1.0),
            ]);
            ia.core.step_headpat_scrub(norm, rect.width(), rect.height(), phrases);
        } else {
            ia.core.step_headpat_scrub(None, rect.width(), rect.height(), phrases);
        }

        if !self.in_app_dragging {
            if resp.double_clicked() {
                ia.core.trigger_dance(phrases);
            } else if resp.clicked() && (self.speaking || self.listening) {
                self.hushed = true;
            } else if resp.clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let rx = (p.x - rect.left()) / rect.width().max(1.0);
                    let ry = (p.y - rect.top()) / rect.height().max(1.0);
                    ia.core.handle_character_click(rx, ry, phrases);
                }
            }
        }

        resp.context_menu(|ui| {
            ui.set_min_width(196.0);
            // She is here because the desktop pet failed: why, and "Try again".
            if pet_failure_menu(ui, t, prefs) {
                out.prefs_changed = true;
                ui.close();
            }
            ui.menu_button(t.mascot_outfit, |ui| {
                for o in Outfit::ALL {
                    if ui.selectable_label(outfit == o, o.label(prefs.language.is_vi())).clicked() {
                        prefs.mascot_outfit = o.id().into();
                        out.prefs_changed = true;
                        ia.core.trigger_wave(phrases);
                        ui.close();
                    }
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                for (lbl, target_sc) in [("S", 0.70_f32), ("M", 1.00), ("L", 1.45), ("XL", 2.00), ("2XL", 2.65)] {
                    if ui.selectable_label((prefs.mascot_scale - target_sc).abs() < 0.12, lbl).clicked() {
                        prefs.mascot_scale = target_sc;
                        out.prefs_changed = true;
                        ui.close();
                    }
                }
            });
            if ui.checkbox(&mut ia.core.show_mesh, t.mascot_show_mesh).changed() {
                ui.close();
            }
            if ui.button(t.mascot_reset_all).clicked() {
                prefs.mascot_scale = 1.0;
                prefs.mascot_desktop_pos = None;
                self.in_app_drag_offset = Vec2::ZERO;
                out.prefs_changed = true;
                ui.close();
            }
            if ui.button(t.mascot_hide).clicked() {
                prefs.mascot_enabled = false;
                out.prefs_changed = true;
                ui.close();
            }
        });

        if let Some(bubble) = &ia.core.bubble {
            let p_col = if input.dark { &style::DARK } else { &style::LIGHT };
            let max_bw = 192.0_f32;
            let bx = (rect.left() - max_bw + 16.0).max(screen.left() + 12.0);
            let by = (rect.top() + 8.0).max(screen.top() + 44.0);
            egui::Area::new(egui::Id::unique("puni_mascot_bubble"))
                .order(egui::Order::Foreground)
                .fixed_pos(Pos2::new(bx, by))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(p_col.card.gamma_multiply(0.96))
                        .stroke(Stroke::new(1.0, p_col.border_strong))
                        .corner_radius(12.0)
                        .inner_margin(Margin::symmetric(10, 7))
                        .shadow(Shadow { offset: [0, 3], blur: 10, spread: 0, color: Color32::from_black_alpha(if input.dark { 85 } else { 28 }) })
                        .show(ui, |ui| {
                            ui.set_max_width(max_bw);
                            ui.label(RichText::new(&bubble.text).font(FontId::proportional(12.0)).color(p_col.fg));
                        });
                });
        }

        ctx.request_repaint_after(period);
        out
    }
}

/// Plain words for why the desktop pet went back into the app (`PetFailure::kind`).
pub fn pet_failure_words(t: &Tr, kind: &str) -> &'static str {
    match kind {
        "gpu" => t.mascot_pet_err_gpu,
        "dcomp" => t.mascot_pet_err_dcomp,
        "driver" => t.mascot_pet_err_driver,
        "crash" => t.mascot_pet_err_crash,
        "spawn" => t.mascot_pet_err_spawn,
        _ => t.mascot_pet_err_start,
    }
}

/// "Try again": the reason goes, the pet is started afresh (the host forgot
/// its failures when desktop mode went off).
fn retry_desktop_pet(prefs: &mut Prefs) {
    prefs.mascot_pet_error = None;
    prefs.mascot_enabled = true;
    prefs.mascot_desktop_mode = true;
}

/// Opens the pet's log in the default editor (made empty when there is none yet).
fn open_pet_log() {
    let path = crate::mascot_host::pet_log_path();
    if !path.exists() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(&path);
    }
    crate::platform::open(&path.to_string_lossy());
}

/// The failure to show: only while the mascot is in the app because of it.
fn shown_failure(prefs: &Prefs) -> Option<crate::prefs::PetFailure> {
    prefs.mascot_pet_error.clone().filter(|_| !prefs.mascot_desktop_mode)
}

/// At the top of the mascot's right-click menu: why she is not on the
/// desktop, "Try again" and "Open log". True when `prefs` changed (close the menu).
pub fn pet_failure_menu(ui: &mut egui::Ui, t: &Tr, prefs: &mut Prefs) -> bool {
    let Some(failure) = shown_failure(prefs) else { return false };
    let p = *style::palette(ui);
    // Left-aligned (menus justify their rows, which spreads wrapped words
    // apart), and wrapped instead of widening the menu.
    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_max_width(300.0);
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(t.mascot_pet_failed).size(12.5).color(p.warn)).wrap());
        ui.add(egui::Label::new(RichText::new(pet_failure_words(t, &failure.kind)).size(12.5).color(p.body)).wrap());
        ui.add_space(4.0);
    })
    .response
    .on_hover_text(&failure.detail);
    let mut changed = false;
    if style::menu_action(ui, crate::icons::Icon::ROTATE, t.mascot_pet_retry, false).clicked() {
        retry_desktop_pet(prefs);
        changed = true;
    }
    if style::menu_action(ui, crate::icons::Icon::FILE_TEXT, t.mascot_pet_open_log, false).clicked() {
        open_pet_log();
        ui.close();
    }
    style::menu_separator(ui);
    changed
}

/// Under the desktop-pet switch in Settings: why she went back into the app,
/// the technical reason, "Try again" and "Open log". True when `prefs` changed.
pub fn pet_failure_note(ui: &mut egui::Ui, t: &Tr, prefs: &mut Prefs) -> bool {
    let Some(failure) = shown_failure(prefs) else { return false };
    let p = *style::palette(ui);
    let mut changed = false;
    ui.add_space(4.0);
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(12)
        .inner_margin(Margin { left: 14, right: 14, top: 10, bottom: 10 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                crate::icons::paint(
                    ui.painter(),
                    egui::Rect::from_min_size(ui.cursor().min + Vec2::new(0.0, 1.0), Vec2::splat(16.0)),
                    crate::icons::Icon::ALERT,
                    p.warn,
                );
                ui.add_space(24.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(t.mascot_pet_failed).color(p.fg));
                    ui.label(RichText::new(pet_failure_words(t, &failure.kind)).color(p.body));
                    if !failure.detail.is_empty() {
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(RichText::new(format!("{}: {}", t.mascot_pet_detail, failure.detail)).size(11.5).color(p.muted_fg))
                                .selectable(true),
                        );
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if style::primary_button(ui, Some(crate::icons::Icon::ROTATE), t.mascot_pet_retry).clicked() {
                            retry_desktop_pet(prefs);
                            changed = true;
                        }
                        if style::secondary_button(ui, Some(crate::icons::Icon::FILE_TEXT), t.mascot_pet_open_log).clicked() {
                            open_pet_log();
                        }
                    });
                });
            });
        });
    ui.add_space(4.0);
    changed
}

/// The outfits as picture cards (Settings): a click changes clothes. True when changed.
pub fn outfit_picker(ui: &mut egui::Ui, t: &Tr, prefs: &mut Prefs) -> bool {
    const PIC: Vec2 = Vec2::new(96.0, 144.0);
    let p = *style::palette(ui);
    let worn = Outfit::from_id(&prefs.mascot_outfit);
    let mut changed = false;
    ui.add_space(6.0);
    ui.label(RichText::new(t.mascot_outfit_row).color(p.body));
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(10.0, 10.0);
        for o in Outfit::ALL {
            let key = egui::Id::unique(("mascot-outfit-thumb", o.id()));
            let tex = ui.ctx().data(|d| d.get_temp::<TextureHandle>(key)).or_else(|| {
                let (w, h, rgba) = punibot_mascot::decode_layer_rgba(&format!("outfits/{}/thumb.webp", o.id()))?;
                let tex = ui.ctx().load_texture(
                    format!("mascot-thumb-{}", o.id()),
                    color_image_srgb_premul([w as usize, h as usize], &rgba),
                    TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..TextureOptions::LINEAR },
                );
                ui.ctx().data_mut(|d| d.insert_temp(key, tex.clone()));
                Some(tex)
            });
            let (rect, resp) = ui.allocate_exact_size(PIC + Vec2::new(24.0, 44.0), Sense::click());
            let on = o == worn;
            let hov = style::hover_t(ui, &resp);
            let fill = style::mix(p.card, p.sidebar_hover, if on { 1.0 } else { hov });
            let edge = if on { p.accent } else { style::mix(p.border, p.border_strong, hov) };
            ui.painter().rect(rect, 12.0, fill, Stroke::new(if on { 1.5 } else { 1.0 }, edge), egui::StrokeKind::Inside);
            if let Some(tex) = tex {
                let at = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 10.0 + PIC.y * 0.5), PIC);
                ui.painter().image(tex.id(), at, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            }
            ui.painter().text(
                Pos2::new(rect.center().x, rect.bottom() - 17.0),
                egui::Align2::CENTER_CENTER,
                o.label(prefs.language.is_vi()),
                FontId::proportional(12.5),
                if on { p.fg } else { p.body },
            );
            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                prefs.mascot_outfit = o.id().into();
                changed = true;
            }
        }
    });
    ui.add_space(6.0);
    changed
}

fn draw_in_app_character(core: &MascotCore, textures: &[TextureHandle], painter: &egui::Painter, rect: Rect) {
    let list = core.build_draw_list(rect.height());
    let draw_cmd = |cmd: &punibot_mascot::DrawCmd| {
        let Some(geom) = core.geometries.get(cmd.layer_idx) else { return };
        let Some(tex) = textures.get(cmd.layer_idx) else { return };
        if cmd.tint[3] <= 3 || geom.indices.is_empty() {
            return;
        }
        let center = rect.center() + Vec2::new(cmd.offset_px[0], cmd.offset_px[1]);
        let half_h = rect.height() * 0.5;
        let to_screen = |mx: f32, my: f32| Pos2::new(center.x + mx * half_h, center.y - my * half_h);
        let tint = color32_srgb_premul(cmd.tint[0], cmd.tint[1], cmd.tint[2], cmd.tint[3]);
        let mut mesh = egui::epaint::Mesh::with_texture(tex.id());
        mesh.vertices.reserve(geom.verts.len());
        for (gv, &[dx, dy]) in geom.verts.iter().zip(geom.deformed.iter()) {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: to_screen(dx, dy),
                uv: egui::pos2(gv.u, gv.v),
                color: tint,
            });
        }
        mesh.indices.extend_from_slice(&geom.indices);
        painter.add(egui::Shape::Mesh(mesh.into()));
        if cmd.wire && cmd.tint[3] > 64 {
            let wc = geom.wire_color_rgba;
            let stroke = Stroke::new(0.65, color32_srgb_premul(wc[0], wc[1], wc[2], wc[3]));
            for tri in geom.indices.chunks_exact(3) {
                let p0 = to_screen(geom.deformed[tri[0] as usize][0], geom.deformed[tri[0] as usize][1]);
                let p1 = to_screen(geom.deformed[tri[1] as usize][0], geom.deformed[tri[1] as usize][1]);
                let p2 = to_screen(geom.deformed[tri[2] as usize][0], geom.deformed[tri[2] as usize][1]);
                painter.line_segment([p0, p1], stroke);
                painter.line_segment([p1, p2], stroke);
                painter.line_segment([p2, p0], stroke);
            }
        }
    };

    for cmd in list.cmds.iter().take(list.blush_after) {
        draw_cmd(cmd);
    }
    if let Some(blushes) = &list.blushes {
        let half_h = rect.height() * 0.5;
        let center = rect.center();
        for b in blushes {
            let sp = Pos2::new(center.x + b.model_pt[0] * half_h, center.y - b.model_pt[1] * half_h);
            let rx = b.rx_frac * rect.height();
            let ry = b.ry_frac * rect.height();
            for (sc, alpha) in b.alpha_scales {
                painter.add(egui::Shape::ellipse_filled(
                    sp,
                    Vec2::new(rx * sc, ry * sc),
                    color32_srgb_premul(246, 126, 142, alpha),
                ));
            }
        }
    }
    for cmd in list.cmds.iter().skip(list.blush_after) {
        draw_cmd(cmd);
    }
}

fn draw_in_app_particles(core: &MascotCore, painter: &egui::Painter, rect: Rect) {
    let now = Instant::now();
    for pt in &core.particles {
        let pos = Pos2::new(rect.left() + pt.norm_x * rect.width(), rect.top() + pt.norm_y * rect.height());
        let age = now.duration_since(pt.born).as_secs_f32() / pt.life;
        let alpha = ((1.0 - age).clamp(0.0, 1.0) * 235.0) as u8;
        match pt.kind {
            ParticleKind::Heart => {
                let c = color32_srgb_premul(245, 108, 132, alpha);
                let r = pt.size * 0.34;
                painter.circle_filled(pos + Vec2::new(-r * 0.72, -r * 0.3), r, c);
                painter.circle_filled(pos + Vec2::new(r * 0.72, -r * 0.3), r, c);
                painter.add(egui::Shape::convex_polygon(
                    vec![pos + Vec2::new(-r * 1.55, 0.0), pos + Vec2::new(r * 1.55, 0.0), pos + Vec2::new(0.0, r * 1.9)],
                    c,
                    Stroke::NONE,
                ));
            }
            ParticleKind::Sparkle => {
                let c = color32_srgb_premul(246, 178, 72, alpha);
                let s = pt.size * 0.55;
                painter.line_segment([pos - Vec2::new(s, 0.0), pos + Vec2::new(s, 0.0)], Stroke::new(1.8, c));
                painter.line_segment([pos - Vec2::new(0.0, s), pos + Vec2::new(0.0, s)], Stroke::new(1.8, c));
            }
            ParticleKind::Note => {
                let c = color32_srgb_premul(238, 138, 62, alpha);
                painter.circle_filled(pos, pt.size * 0.28, c);
                painter.line_segment([pos + Vec2::new(pt.size * 0.24, 0.0), pos + Vec2::new(pt.size * 0.24, -pt.size * 0.9)], Stroke::new(1.7, c));
                painter.line_segment([pos + Vec2::new(pt.size * 0.24, -pt.size * 0.9), pos + Vec2::new(pt.size * 0.65, -pt.size * 0.65)], Stroke::new(1.8, c));
            }
            ParticleKind::Zzz => {
                let c = color32_srgb_premul(155, 165, 195, alpha);
                painter.text(pos, egui::Align2::CENTER_CENTER, "Z", FontId::proportional(pt.size), c);
            }
        }
    }
}

#[allow(dead_code)]
fn _unused_duration_marker() -> Duration {
    Duration::from_millis(16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn she_speaks_the_language_a_pack_is_based_on() {
        let says = |lang: Lang| Mascot::phrases_for_lang(&lang).say_hello;
        assert_ne!(MascotPhrases::VI.say_hello, MascotPhrases::EN.say_hello);
        assert_eq!((says(Lang::Vi), says(Lang::En)), (MascotPhrases::VI.say_hello, MascotPhrases::EN.say_hello));
        // (There is no such file: a pack that says nothing is based on English.)
        assert_eq!(says(Lang::Custom("no-such-pack".into())), MascotPhrases::EN.say_hello);
    }
}
