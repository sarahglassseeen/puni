//! DX12 DirectComposition Stationary Desktop Pet Overlay (`PUNI.exe mascot`).
//!
//! Renders on an unredirected `WS_EX_NOREDIRECTIONBITMAP` + `IDCompositionVisual` swapchain
//! statically covering the desktop work area. Dragging & zooming transform only GPU geometry —
//! the Win32 window never moves or resizes, eliminating drag trails and top-edge frame lines.

#[cfg(windows)]
mod win_overlay {
    use eframe::egui::{
        self, Color32, FontData, FontFamily, FontId, Margin, Pos2, Rect, RichText, Sense, Shadow,
        Stroke, TextureHandle, TextureOptions, Vec2,
    };
    use eframe::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
    use punibot_mascot::{
        clamp, lerp, LoadedRigData, Mood, Move, MascotCore, MascotInput, MascotPhrases,
        Outfit, ParticleKind, BASE_HEIGHT_PT, PET_WINDOW_TITLE, SCALE_MAX, SCALE_MIN,
    };
    use serde::{Deserialize, Serialize};
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LBUTTON};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowLongPtrW, IsWindow, SetWindowLongPtrW, SetWindowPos,
        SystemParametersInfoW, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST, MA_NOACTIVATE, SPI_GETWORKAREA,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, WM_MOUSEACTIVATE,
        WM_NCACTIVATE, WM_NCPAINT, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
        WS_THICKFRAME,
    };

    const SUBCLASS_ID: usize = 0x5055_4E49; // "PUNI"
    const BUBBLE_MAX_W: f32 = 196.0;

    /// Gamma-space premultiplication matching `egui-wgpu` (`fs_main_gamma_framebuffer` +
    /// `Blend(One, OneMinusSrcAlpha)` on `Bgra8Unorm`) so semi-transparent feather edges and
    /// soft overlays blend accurately without over-bright white halos or glowing eye boxes.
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
        egui::ColorImage { size, pixels }
    }

    #[derive(Debug, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    enum HostCmd {
        Sync {
            lang: String,
            scale: f32,
            click_through: bool,
            desktop_pos: Option<[f32; 2]>,
            dark: bool,
            #[serde(default)]
            outfit: String,
        },
        State {
            running: bool,
            streaming: bool,
            typing: bool,
        },
        /// The user sent a message.
        UserMsg,
        /// The AI feels this about what it is saying now.
        Feel {
            mood: String,
            #[serde(default)]
            gesture: Option<String>,
        },
        /// Somebody said "Hey PUNI".
        Called,
        Stream {
            chunk: String,
        },
        Tool {
            name: String,
        },
        TurnDone,
        TurnError {
            error: String,
        },
        /// A spoken reply plays (`level` is its loudness now) or the microphone records.
        Speech {
            speaking: bool,
            level: f32,
            listening: bool,
        },
        /// The part of a spoken reply that just started.
        Caption {
            text: String,
        },
        Reset,
        Quit,
    }

    #[derive(Debug, Serialize)]
    #[serde(tag = "ev", rename_all = "snake_case")]
    enum PetEvent {
        Prefs {
            scale: f32,
            click_through: bool,
            desktop_pos: Option<[f32; 2]>,
            outfit: &'static str,
        },
        Hide,
        FallbackInApp,
        /// A line the mascot said, for the app to speak aloud.
        Said {
            text: String,
        },
        /// She was clicked while she spoke (be quiet) or listened (that was all, answer).
        Hush,
    }

    fn emit_event(ev: &PetEvent) {
        if let Ok(line) = serde_json::to_string(ev) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }

    fn work_area_px() -> (i32, i32, i32, i32) {
        let mut rc = RECT::default();
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut rc as *mut RECT).cast()),
                Default::default(),
            )
        }
        .is_ok();
        if ok && rc.right > rc.left && rc.bottom > rc.top {
            (rc.left, rc.top, rc.right, rc.bottom)
        } else {
            (0, 0, 1920, 1040)
        }
    }

    fn system_dpi_scale() -> f32 {
        let dpi = unsafe { GetDpiForSystem() };
        if dpi > 0 {
            (dpi as f32 / 96.0).max(1.0)
        } else {
            1.0
        }
    }

    fn install_windows_fonts(ctx: &egui::Context) {
        let fonts_dir = std::env::var_os("WINDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "C:\\Windows".into())
            .join("Fonts");
        for (file, prio) in [
            ("segoeui.ttf", FontPriority::Highest),
            ("seguisym.ttf", FontPriority::Lowest),
        ] {
            if let Ok(bytes) = std::fs::read(fonts_dir.join(file)) {
                ctx.add_font(FontInsert::new(
                    file,
                    FontData::from_owned(bytes),
                    vec![InsertFontFamily {
                        family: FontFamily::Proportional,
                        priority: prio,
                    }],
                ));
            }
        }
    }

    static MENU_ALLOW_ACTIVATE: AtomicBool = AtomicBool::new(false);

    unsafe extern "system" fn overlay_subclass(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        match msg {
            WM_NCACTIVATE => DefSubclassProc(hwnd, msg, wp, LPARAM(-1)),
            WM_NCPAINT => LRESULT(0),
            WM_MOUSEACTIVATE => {
                if MENU_ALLOW_ACTIVATE.load(Ordering::Relaxed) {
                    DefSubclassProc(hwnd, msg, wp, lp)
                } else {
                    LRESULT(MA_NOACTIVATE as isize)
                }
            }
            _ => DefSubclassProc(hwnd, msg, wp, lp),
        }
    }

    unsafe fn apply_overlay_styles(
        hwnd: HWND,
        want_passthrough: bool,
        work_area: (i32, i32, i32, i32),
    ) {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let remove = WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
        let want_style = ((style & !remove) | WS_POPUP.0) as isize;
        let mut frame_changed = false;
        if want_style != style as isize {
            SetWindowLongPtrW(hwnd, GWL_STYLE, want_style);
            frame_changed = true;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        // WS_EX_TRANSPARENT lets clicks through only on a layered window; without
        // WS_EX_LAYERED this full-work-area overlay swallowed every click on the
        // screen. Opaque layering (alpha 255) keeps the DirectComposition picture.
        let want_ex = ((ex & !(WS_EX_APPWINDOW.0 | WS_EX_TRANSPARENT.0))
            | WS_EX_TOOLWINDOW.0
            | WS_EX_TOPMOST.0
            | WS_EX_NOACTIVATE.0
            | WS_EX_LAYERED.0
            | if want_passthrough { WS_EX_TRANSPARENT.0 } else { 0 }) as isize;
        if want_ex != ex as isize {
            let newly_layered = ex & WS_EX_LAYERED.0 == 0;
            if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_APPWINDOW.0))
                != (want_ex as u32 & (WS_EX_TOOLWINDOW.0 | WS_EX_APPWINDOW.0))
            {
                frame_changed = true;
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, want_ex);
            if newly_layered {
                use windows::Win32::Foundation::COLORREF;
                use windows::Win32::UI::WindowsAndMessaging::{SetLayeredWindowAttributes, LWA_ALPHA};
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            }
        }
        let topmost = (ex & WS_EX_TOPMOST.0) != 0;
        if frame_changed {
            use windows::Win32::Graphics::Dwm::{
                DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
                DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
            };
            let ncrp = DWMNCRP_DISABLED.0 as u32;
            let noround = DWMWCP_DONOTROUND.0 as u32;
            let noborder = DWMWA_COLOR_NONE;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_NCRENDERING_POLICY, (&ncrp as *const u32).cast(), 4);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, (&noround as *const u32).cast(), 4);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, (&noborder as *const u32).cast(), 4);
        }
        if frame_changed || !topmost {
            let (wl, wt, wr, wb) = work_area;
            let mut flags = SWP_NOACTIVATE;
            if frame_changed {
                flags |= SWP_FRAMECHANGED;
            }
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, wl, wt, wr - wl, wb - wt, flags);
        }
    }

    #[derive(Clone)]
    struct HitZones {
        win_origin_px: (i32, i32),
        ppp: f32,
        char_rect: Rect,
        bubble_rect: Option<Rect>,
        dragging: bool,
        menu_open: bool,
        click_through: bool,
        silhouette: punibot_mascot::SilhouetteMask,
    }

    impl HitZones {
        fn is_interactive_at_cursor(&self, cur: (i32, i32), ctrl_down: bool) -> bool {
            if self.dragging || self.menu_open {
                return true;
            }
            if self.click_through && !ctrl_down {
                return false;
            }
            let p = Pos2::new(
                (cur.0 - self.win_origin_px.0) as f32 / self.ppp,
                (cur.1 - self.win_origin_px.1) as f32 / self.ppp,
            );
            if self.bubble_rect.is_some_and(|r| r.expand(4.0).contains(p)) {
                return true;
            }
            let u = (p.x - self.char_rect.left()) / self.char_rect.width().max(1.0);
            let v = (p.y - self.char_rect.top()) / self.char_rect.height().max(1.0);
            self.silhouette.hit_test_norm(u, v)
        }
    }

    fn spawn_passthrough_watcher(hwnd_raw: isize, ctx: egui::Context, shared: Arc<Mutex<HitZones>>) {
        let _ = std::thread::Builder::new()
            .name("puni-pet-hit".into())
            .spawn(move || {
                let mut was_passthrough: Option<bool> = None;
                let mut last_cur = (i32::MIN, i32::MIN);
                let mut counter = 0u32;
                loop {
                    std::thread::sleep(Duration::from_millis(25));
                    let hwnd = HWND(hwnd_raw as *mut _);
                    unsafe {
                        if !IsWindow(hwnd).as_bool() {
                            return;
                        }
                        let mut pt = POINT::default();
                        if GetCursorPos(&mut pt).is_err() {
                            continue;
                        }
                        let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                        let interactive = shared
                            .lock()
                            .map(|hz| hz.is_interactive_at_cursor((pt.x, pt.y), ctrl))
                            .unwrap_or(false);
                        let want_passthrough = !interactive;
                        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                        let is_passthrough = (ex & WS_EX_TRANSPARENT.0) != 0;
                        if is_passthrough != want_passthrough || was_passthrough != Some(want_passthrough) {
                            let next_ex = if want_passthrough {
                                ex | WS_EX_TRANSPARENT.0
                            } else {
                                ex & !WS_EX_TRANSPARENT.0
                            };
                            if next_ex != ex {
                                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next_ex as isize);
                            }
                            was_passthrough = Some(want_passthrough);
                            ctx.request_repaint();
                        } else if interactive && last_cur != (pt.x, pt.y) {
                            ctx.request_repaint();
                        } else if !want_passthrough || counter % 3 == 0 {
                            // Periodic cursor gaze refresh when cursor moves anywhere on desktop
                            if last_cur != (pt.x, pt.y) {
                                ctx.request_repaint();
                            }
                        }
                        last_cur = (pt.x, pt.y);
                        counter = counter.wrapping_add(1);
                    }
                }
            });
    }

    struct DragState {
        start_cursor_px: (i32, i32),
        start_char_pos: Pos2,
        last_pos: Pos2,
        moved: bool,
    }

    /// A layer picture made by the level worker: (wardrobe generation, layer,
    /// level, width, height, RGBA).
    type LevelReady = (u32, usize, u32, u32, u32, Vec<u8>);

    /// Asks the level worker for a layer: (wardrobe generation, layer, level, file).
    type LevelAsk = (u32, usize, u32, String);

    /// One layer's texture: the picture halved `level` times (0 = as stored).
    struct LayerTex {
        tex: TextureHandle,
        level: u32,
    }

    /// The level a layer needs to be drawn `shown` pixels tall: halved as often
    /// as it stays at least that tall (so the sampler never shrinks it more
    /// than 2×) and at least 48 px, and small enough for the GPU (`max_side`).
    fn level_for(w: u32, h: u32, shown: f32, max_side: u32) -> u32 {
        let need = (shown.ceil() as u32).max(48);
        let mut k = 0;
        while (h >> (k + 1)) >= need && (w >> (k + 1)) >= 4 {
            k += 1;
        }
        while (w >> k).max(h >> k) > max_side && (h >> (k + 1)) >= 1 {
            k += 1;
        }
        k
    }

    /// The layer picture at `level` (shrunk once, with a kernel as wide as the shrink).
    fn picture_at(w: u32, h: u32, rgba: Vec<u8>, level: u32) -> (u32, u32, Vec<u8>) {
        if level == 0 {
            return (w, h, rgba);
        }
        let (nw, nh) = ((w >> level).max(1), (h >> level).max(1));
        (nw, nh, punibot_mascot::resample_rgba(&rgba, w, h, nw, nh))
    }

    /// An outfit ready to put on: the rig and its pictures at the size they are drawn.
    struct Clothes {
        outfit: Outfit,
        data: LoadedRigData,
        images: Vec<(egui::ColorImage, u32)>,
        /// Each layer's stored size and file.
        src: Vec<(u32, u32, String)>,
        bboxes: Vec<[f32; 4]>,
    }

    impl Clothes {
        /// Decodes an outfit for a canvas `canvas_px` tall (slow: off the UI thread).
        /// The stored pictures are dropped as soon as their copies are made.
        fn prepare(outfit: Outfit, canvas_px: f32, max_side: u32) -> Option<Self> {
            let mut data = LoadedRigData::decode(outfit)?;
            let bboxes: Vec<[f32; 4]> = data.manifest.layers.iter().map(|l| l.bbox).collect();
            let mut images = Vec::with_capacity(data.layers.len());
            let mut src = Vec::with_capacity(data.layers.len());
            for (i, dl) in data.layers.iter_mut().enumerate() {
                let bbox = bboxes.get(i).copied().unwrap_or([0.0, 0.0, 1.0, 1.0]);
                let level = level_for(dl.width, dl.height, (bbox[3] - bbox[1]).abs() * canvas_px, max_side);
                let (w, h, rgba) = picture_at(dl.width, dl.height, std::mem::take(&mut dl.rgba), level);
                images.push((color_image_srgb_premul([w as usize, h as usize], &rgba), level));
                src.push((dl.width, dl.height, dl.geometry.file.clone()));
            }
            Some(Self { outfit, data, images, src, bboxes })
        }

        fn textures(images: Vec<(egui::ColorImage, u32)>, ctx: &egui::Context) -> Vec<Option<LayerTex>> {
            images
                .into_iter()
                .enumerate()
                .map(|(i, (image, level))| Some(LayerTex { tex: ctx.load_texture(format!("pet-layer-{i}"), image, TextureOptions::LINEAR), level }))
                .collect()
        }
    }

    struct PetOverlayApp {
        core: MascotCore,
        /// Per layer, one texture: the picture halved to the size it is drawn
        /// at (wgpu here has no mipmaps, and keeping every size of 43 layers
        /// cost ~45 MB). When the zoom settles on another size the level worker
        /// decodes the layer again from the embedded PNG and sends that size
        /// (`want_levels`, `take_levels`); until then the old one is drawn.
        layers: Vec<Option<LayerTex>>,
        /// Each layer's stored size and PNG file.
        layer_src: Vec<(u32, u32, String)>,
        /// The level asked of the worker and not yet received, per layer.
        pending: Vec<Option<u32>>,
        level_tx: mpsc::Sender<LevelAsk>,
        level_rx: mpsc::Receiver<LevelReady>,
        max_side: u32,
        /// Each layer's box on the canvas (its share of the drawn height).
        bboxes: Vec<[f32; 4]>,
        outfit: Outfit,
        /// The clothes being prepared on another thread, and for which outfit.
        changing: Option<(Outfit, mpsc::Receiver<Option<Clothes>>)>,
        /// Goes up with every change of clothes, so pictures made for the old ones are dropped.
        generation: u32,
        lang: String,
        scale: f32,
        /// The size on screen, easing toward `scale` so zoom steps glide.
        shown_scale: f32,
        click_through: bool,
        dark: bool,
        input: MascotInput,
        char_pos: Option<Pos2>,
        saved_pos: Option<[f32; 2]>,
        drag: Option<DragState>,
        rx: mpsc::Receiver<HostCmd>,
        hwnd: isize,
        work_area: (i32, i32, i32, i32),
        hit: Arc<Mutex<HitZones>>,
        watcher_started: bool,
        meter: Option<FrameMeter>,
    }

    impl PetOverlayApp {
        fn new(
            cc: &eframe::CreationContext<'_>,
            rx: mpsc::Receiver<HostCmd>,
            work_area: (i32, i32, i32, i32),
            outfit: Outfit,
        ) -> Self {
            install_windows_fonts(&cc.egui_ctx);
            // No texture may exceed the GPU's limit (often 2048 px; the body is ~2070 px tall):
            // egui panics on a larger one.
            let max_side = (cc.egui_ctx.input(|i| i.max_texture_side) as u32).max(256);
            let ppp = cc.egui_ctx.pixels_per_point().max(1.0);
            let Clothes { outfit, data, images, src: layer_src, bboxes } =
                Clothes::prepare(outfit, BASE_HEIGHT_PT * ppp, max_side).expect("embedded punibot-mascot rig assets must decode");
            let layers = Clothes::textures(images, &cc.egui_ctx);
            // The level worker: decodes a layer again and shrinks it to the
            // level asked for. Only the newest request per layer is served.
            let (level_tx, req_rx) = mpsc::channel::<LevelAsk>();
            let (ready_tx, level_rx) = mpsc::channel::<LevelReady>();
            let wake = cc.egui_ctx.clone();
            let _ = std::thread::Builder::new().name("puni-pet-levels".into()).spawn(move || {
                while let Ok(first) = req_rx.recv() {
                    let mut asked = vec![first];
                    asked.extend(req_rx.try_iter());
                    let mut newest: Vec<LevelAsk> = Vec::new();
                    for ask in asked {
                        newest.retain(|old| old.1 != ask.1);
                        newest.push(ask);
                    }
                    for (generation, i, k, file) in newest {
                        let Some((w, h, rgba)) = punibot_mascot::decode_layer_rgba(&file) else { continue };
                        let (w, h, rgba) = picture_at(w, h, rgba, k);
                        if ready_tx.send((generation, i, k, w, h, rgba)).is_err() {
                            return;
                        }
                        wake.request_repaint();
                    }
                }
            });
            let pending = vec![None; layers.len()];
            let core = MascotCore::from_decoded(data);
            let sil = core.silhouette.clone();
            let hit = Arc::new(Mutex::new(HitZones {
                win_origin_px: (work_area.0, work_area.1),
                ppp: cc.egui_ctx.pixels_per_point().max(1.0),
                char_rect: Rect::NOTHING,
                bubble_rect: None,
                dragging: false,
                menu_open: false,
                click_through: false,
                silhouette: sil,
            }));
            Self {
                core,
                layers,
                layer_src,
                pending,
                level_tx,
                level_rx,
                max_side,
                bboxes,
                outfit,
                changing: None,
                generation: 0,
                lang: "vi".into(),
                scale: 1.0,
                shown_scale: 1.0,
                click_through: false,
                dark: false,
                input: MascotInput::default(),
                char_pos: None,
                saved_pos: None,
                drag: None,
                rx,
                hwnd: 0,
                work_area,
                hit,
                watcher_started: false,
                meter: FrameMeter::new(),
            }
        }

        /// Changes clothes, keeping what she is doing. They are prepared on
        /// another thread while she goes on moving (`take_clothes`).
        fn wear(&mut self, ctx: &egui::Context, outfit: Outfit) {
            let next = self.changing.as_ref().map_or(self.outfit, |(o, _)| *o);
            if outfit == next {
                return;
            }
            let canvas_px = BASE_HEIGHT_PT * self.scale * ctx.pixels_per_point().max(1.0);
            let (tx, rx) = mpsc::channel();
            let (max_side, wake) = (self.max_side, ctx.clone());
            let started = std::thread::Builder::new().name("puni-pet-clothes".into()).spawn(move || {
                let _ = tx.send(Clothes::prepare(outfit, canvas_px, max_side));
                wake.request_repaint();
            });
            self.changing = started.is_ok().then_some((outfit, rx));
        }

        /// Puts on the clothes that are ready.
        fn take_clothes(&mut self, ctx: &egui::Context) {
            let Some((_, rx)) = &self.changing else { return };
            let ready = match rx.try_recv() {
                Ok(c) => c,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => None,
            };
            self.changing = None;
            let Some(Clothes { outfit, data, images, src, bboxes }) = ready else { return };
            self.layers = Clothes::textures(images, ctx);
            self.pending = vec![None; self.layers.len()];
            self.layer_src = src;
            self.bboxes = bboxes;
            self.generation = self.generation.wrapping_add(1);
            self.outfit = outfit;
            self.core.wear(data);
            if let Ok(mut hz) = self.hit.lock() {
                hz.silhouette = self.core.silhouette.clone();
            }
            ctx.request_repaint();
        }

        /// Asks the worker for the level each layer needs at the zoom the
        /// character is settling on (`scale`, not the easing `shown_scale`, so
        /// a zoom step asks once).
        fn want_levels(&mut self, ppp: f32) {
            let canvas_px = BASE_HEIGHT_PT * self.scale * ppp;
            for i in 0..self.layers.len() {
                let Some((w, h, file)) = self.layer_src.get(i) else { continue };
                let (w, h) = (*w, *h);
                let bbox = self.bboxes.get(i).copied().unwrap_or([0.0, 0.0, 1.0, 1.0]);
                let want = level_for(w, h, (bbox[3] - bbox[1]).abs() * canvas_px, self.max_side);
                let have = self.layers[i].as_ref().map(|t| t.level);
                if have != Some(want) && self.pending[i] != Some(want) && self.level_tx.send((self.generation, i, want, file.clone())).is_ok() {
                    self.pending[i] = Some(want);
                }
            }
        }

        /// Swaps in the layer sizes that arrived (a few per frame); the old
        /// texture is freed when its handle drops.
        fn take_levels(&mut self, ctx: &egui::Context) {
            for _ in 0..6 {
                let Ok((generation, i, level, w, h, rgba)) = self.level_rx.try_recv() else { return };
                if generation != self.generation {
                    continue;
                }
                if self.pending.get(i).copied().flatten() == Some(level) {
                    self.pending[i] = None;
                }
                let image = color_image_srgb_premul([w as usize, h as usize], &rgba);
                drop(rgba);
                let tex = ctx.load_texture(format!("pet-layer-{i}"), image, TextureOptions::LINEAR);
                if let Some(slot) = self.layers.get_mut(i) {
                    *slot = Some(LayerTex { tex, level });
                }
                ctx.request_repaint();
            }
        }

        /// The texture of a layer.
        fn pick_texture(&self, idx: usize, _canvas_px: f32) -> Option<&TextureHandle> {
            self.layers.get(idx)?.as_ref().map(|t| &t.tex)
        }

        fn phrases(&self) -> &'static MascotPhrases {
            MascotPhrases::for_lang(&self.lang)
        }

        fn emit_prefs(&self) {
            emit_event(&PetEvent::Prefs {
                scale: self.scale,
                click_through: self.click_through,
                desktop_pos: self.char_pos.map(|p| [p.x, p.y]),
                outfit: self.changing.as_ref().map_or(self.outfit, |(o, _)| *o).id(),
            });
        }

        fn clamp_char_pos(&self, pos: Pos2, screen: Rect, char_w: f32, char_h: f32) -> Pos2 {
            let min_x = screen.left() - char_w * 0.42;
            let max_x = (screen.right() - char_w * 0.58).max(min_x);
            let min_y = screen.top() - char_h * 0.18;
            let max_y = (screen.bottom() - (char_h * 0.35).min(180.0)).max(min_y);
            Pos2::new(pos.x.clamp(min_x, max_x), pos.y.clamp(min_y, max_y))
        }

        fn default_char_pos(&self, screen: Rect, char_w: f32, char_h: f32) -> Pos2 {
            Pos2::new(
                screen.right() - char_w - 18.0,
                screen.bottom() - char_h - 40.0,
            )
        }

        fn apply_scale(&mut self, next_scale: f32, screen: Rect) {
            let next_scale = next_scale.clamp(SCALE_MIN, SCALE_MAX);
            if (next_scale - self.scale).abs() < 0.002 {
                return;
            }
            let aspect = self.core.manifest.aspect;
            let old_h = BASE_HEIGHT_PT * self.scale;
            let old_w = old_h * aspect;
            let new_h = BASE_HEIGHT_PT * next_scale;
            let new_w = new_h * aspect;
            let base = self
                .char_pos
                .unwrap_or_else(|| self.default_char_pos(screen, old_w, old_h));
            let shifted = Pos2::new(base.x + (old_w - new_w) * 0.5, base.y + (old_h - new_h));
            self.scale = next_scale;
            self.char_pos = Some(self.clamp_char_pos(shifted, screen, new_w, new_h));
            self.emit_prefs();
        }

        fn poll_host_commands(&mut self, ctx: &egui::Context, screen: Rect) {
            let p = self.phrases();
            while let Ok(cmd) = self.rx.try_recv() {
                match cmd {
                    HostCmd::Sync {
                        lang,
                        scale,
                        click_through,
                        desktop_pos,
                        dark,
                        outfit,
                    } => {
                        if !outfit.is_empty() {
                            self.wear(ctx, Outfit::from_id(&outfit));
                        }
                        self.lang = lang;
                        self.click_through = click_through;
                        self.dark = dark;
                        self.scale = scale.clamp(SCALE_MIN, SCALE_MAX);
                        self.shown_scale = self.scale;
                        self.saved_pos = desktop_pos;
                        let ch = BASE_HEIGHT_PT * self.scale;
                        let cw = ch * self.core.manifest.aspect;
                        if let Some([x, y]) = desktop_pos {
                            self.char_pos = Some(self.clamp_char_pos(Pos2::new(x, y), screen, cw, ch));
                        } else if self.char_pos.is_some() {
                            self.char_pos = Some(self.clamp_char_pos(self.default_char_pos(screen, cw, ch), screen, cw, ch));
                        }
                    }
                    HostCmd::State { running, streaming, typing } => {
                        self.input.running = running;
                        self.input.streaming = streaming;
                        self.input.typing = typing;
                    }
                    HostCmd::UserMsg => self.core.on_user_message(),
                    HostCmd::Feel { mood, gesture } => {
                        if let Some(m) = Mood::from_name(&mood) {
                            self.core.feel(m, gesture.as_deref().and_then(Move::from_name));
                        }
                    }
                    HostCmd::Called => self.core.called(),
                    HostCmd::Stream { chunk } => self.core.on_stream_chunk(&chunk),
                    HostCmd::Tool { name } => self.core.on_tool_activity(&name),
                    HostCmd::TurnDone => self.core.on_turn_done(),
                    HostCmd::TurnError { error } => self.core.on_turn_error(&error, p),
                    HostCmd::Speech { speaking, level, listening } => {
                        if listening && !self.input.listening {
                            self.core.show_text(p.listening, 2.4);
                        }
                        self.input.speaking = speaking;
                        self.input.speech_level = level;
                        self.input.listening = listening;
                    }
                    HostCmd::Caption { text } => self.core.show_caption(&text),
                    HostCmd::Reset => {
                        self.scale = 1.0;
                        self.click_through = false;
                        self.saved_pos = None;
                        let ch = BASE_HEIGHT_PT;
                        let cw = ch * self.core.manifest.aspect;
                        self.char_pos = Some(self.clamp_char_pos(self.default_char_pos(screen, cw, ch), screen, cw, ch));
                        self.emit_prefs();
                    }
                    HostCmd::Quit => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }

        fn draw_character(&self, painter: &egui::Painter, char_rect: Rect, ppp: f32) {
            let list = self.core.build_draw_list(char_rect.height());
            let draw_cmd = |cmd: &punibot_mascot::DrawCmd| {
                let Some(geom) = self.core.geometries.get(cmd.layer_idx) else {
                    return;
                };
                let Some(tex) = self.pick_texture(cmd.layer_idx, char_rect.height() * ppp) else {
                    return;
                };
                if cmd.tint[3] <= 3 || geom.indices.is_empty() {
                    return;
                }
                let center = char_rect.center() + Vec2::new(cmd.offset_px[0], cmd.offset_px[1]);
                let half_h = char_rect.height() * 0.5;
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
                let half_h = char_rect.height() * 0.5;
                let center = char_rect.center();
                for b in blushes {
                    let sp = Pos2::new(center.x + b.model_pt[0] * half_h, center.y - b.model_pt[1] * half_h);
                    let rx = b.rx_frac * char_rect.height();
                    let ry = b.ry_frac * char_rect.height();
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

        fn draw_particles(&self, painter: &egui::Painter, char_rect: Rect, elapsed: f32) {
            let now = Instant::now();
            for pt in &self.core.particles {
                let pos = Pos2::new(
                    char_rect.left() + pt.norm_x * char_rect.width(),
                    char_rect.top() + pt.norm_y * char_rect.height(),
                );
                let age = now.duration_since(pt.born).as_secs_f32() / pt.life;
                let alpha = ((1.0 - age).clamp(0.0, 1.0) * 235.0) as u8;
                let _ = elapsed;
                match pt.kind {
                    ParticleKind::Heart => {
                        let c = color32_srgb_premul(245, 108, 132, alpha);
                        let r = pt.size * 0.34;
                        painter.circle_filled(pos + Vec2::new(-r * 0.72, -r * 0.3), r, c);
                        painter.circle_filled(pos + Vec2::new(r * 0.72, -r * 0.3), r, c);
                        painter.add(egui::Shape::convex_polygon(
                            vec![
                                pos + Vec2::new(-r * 1.55, 0.0),
                                pos + Vec2::new(r * 1.55, 0.0),
                                pos + Vec2::new(0.0, r * 1.9),
                            ],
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
    }

    /// With `PUNIBOT_DEV_FPS` set: writes to stderr, every 120 frames, how evenly
    /// they came and how long each took to prepare.
    struct FrameMeter {
        last: Instant,
        gaps: Vec<f32>,
        work: Vec<f32>,
    }

    impl FrameMeter {
        fn new() -> Option<Self> {
            std::env::var_os("PUNIBOT_DEV_FPS").map(|_| Self { last: Instant::now(), gaps: Vec::new(), work: Vec::new() })
        }

        fn frame(&mut self, began: Instant) {
            self.gaps.push((began - self.last).as_secs_f32() * 1000.0);
            self.last = began;
            self.work.push(began.elapsed().as_secs_f32() * 1000.0);
            if self.gaps.len() < 120 {
                return;
            }
            let sorted = |v: &mut Vec<f32>| {
                v.sort_by(f32::total_cmp);
                (v.iter().sum::<f32>() / v.len() as f32, v[v.len() * 95 / 100], v[v.len() - 1])
            };
            let (gap, gap95, gap_max) = sorted(&mut self.gaps);
            let (work, work95, _) = sorted(&mut self.work);
            eprintln!("[pet] {:.1} fps; gap {gap:.1} ms, 95% {gap95:.1}, longest {gap_max:.1}; work {work:.1} ms, 95% {work95:.1}", 1000.0 / gap);
            self.gaps.clear();
            self.work.clear();
        }
    }

    impl eframe::App for PetOverlayApp {
        fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
            egui::Rgba::TRANSPARENT.to_array()
        }

        fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
            let began = Instant::now();
            if self.hwnd == 0 {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                if let Ok(h) = frame.window_handle() {
                    if let RawWindowHandle::Win32(w) = h.as_raw() {
                        self.hwnd = w.hwnd.get();
                        let hwnd = HWND(self.hwnd as *mut _);
                        let (wl, wt, wr, wb) = self.work_area;
                        unsafe {
                            let _ = SetWindowSubclass(hwnd, Some(overlay_subclass), SUBCLASS_ID, 0);
                            apply_overlay_styles(hwnd, true, self.work_area);
                            let _ = SetWindowPos(
                                hwnd,
                                HWND_TOPMOST,
                                wl,
                                wt,
                                wr - wl,
                                wb - wt,
                                SWP_NOACTIVATE,
                            );
                        }
                    }
                }
            }
            if !self.watcher_started && self.hwnd != 0 {
                self.watcher_started = true;
                spawn_passthrough_watcher(self.hwnd, ctx.clone(), Arc::clone(&self.hit));
            }

            let screen = ctx.screen_rect();
            let ppp = ctx.pixels_per_point().max(1.0);
            self.poll_host_commands(ctx, screen);

            let aspect = self.core.manifest.aspect;
            let char_h = BASE_HEIGHT_PT * self.scale;
            let char_w = char_h * aspect;
            let pos = match self.char_pos {
                Some(p) => self.clamp_char_pos(p, screen, char_w, char_h),
                None => {
                    let init = if let Some([sx, sy]) = self.saved_pos {
                        Pos2::new(sx, sy)
                    } else {
                        self.default_char_pos(screen, char_w, char_h)
                    };
                    let clamped = self.clamp_char_pos(init, screen, char_w, char_h);
                    self.char_pos = Some(clamped);
                    clamped
                }
            };
            self.char_pos = Some(pos);

            let mut cur_px = None;
            unsafe {
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    cur_px = Some((pt.x, pt.y));
                }
            }
            let cur_local = cur_px.map(|(gx, gy)| {
                Pos2::new(
                    (gx - self.work_area.0) as f32 / ppp,
                    (gy - self.work_area.1) as f32 / ppp,
                )
            });

            // Smooth GPU-only drag update before physics tick
            let mut just_finished_drag = false;
            let lbutton_down = unsafe { (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0 };
            if let Some(mut d) = self.drag.take() {
                if lbutton_down {
                    let cur = cur_px.unwrap_or(d.start_cursor_px);
                    let dx_pt = (cur.0 - d.start_cursor_px.0) as f32 / ppp;
                    let dy_pt = (cur.1 - d.start_cursor_px.1) as f32 / ppp;
                    if !d.moved && (dx_pt * dx_pt + dy_pt * dy_pt) > 16.0 {
                        d.moved = true;
                        self.core.begin_drag();
                    }
                    if d.moved {
                        let next = self.clamp_char_pos(
                            d.start_char_pos + Vec2::new(dx_pt, dy_pt),
                            screen,
                            char_w,
                            char_h,
                        );
                        let dt = ctx.input(|i| i.unstable_dt).clamp(0.005, 0.05);
                        let vx = clamp((next.x - d.last_pos.x) / dt, -2200.0, 2200.0);
                        let vy = clamp((next.y - d.last_pos.y) / dt, -2200.0, 2200.0);
                        let blend = 1.0 - (-dt * 18.0).exp();
                        self.core.drag_vel[0] = lerp(self.core.drag_vel[0], vx, blend);
                        self.core.drag_vel[1] = lerp(self.core.drag_vel[1], vy, blend);
                        self.char_pos = Some(next);
                        d.last_pos = next;
                    }
                    self.drag = Some(d);
                } else if d.moved {
                    just_finished_drag = true;
                    let phrases = *self.phrases();
                    self.core.finish_drag(&phrases);
                    self.emit_prefs();
                } else {
                    self.core.drag_vel = [0.0, 0.0];
                }
            }

            let dragging_now = self.drag.as_ref().is_some_and(|d| d.moved);
            let char_pos_final = self.char_pos.unwrap_or(pos);
            // `scale` jumps (wheel ticks, the − / + buttons); the pet on screen
            // eases toward it, keeping its feet where they are.
            let target_rect = Rect::from_min_size(char_pos_final, Vec2::new(char_w, char_h));
            let ease_dt = ctx.input(|i| i.unstable_dt).clamp(0.001, 0.05);
            self.shown_scale += (self.scale - self.shown_scale) * (1.0 - (-ease_dt * 16.0).exp());
            if (self.scale - self.shown_scale).abs() < 0.0015 {
                self.shown_scale = self.scale;
            } else {
                ctx.request_repaint();
            }
            let shown_h = BASE_HEIGHT_PT * self.shown_scale;
            let shown_w = shown_h * aspect;
            let char_rect = Rect::from_min_size(
                Pos2::new(target_rect.center().x - shown_w * 0.5, target_rect.bottom() - shown_h),
                Vec2::new(shown_w, shown_h),
            );

            let sil_hit = cur_local.is_some_and(|p| {
                let u = (p.x - char_rect.left()) / char_rect.width().max(1.0);
                let v = (p.y - char_rect.top()) / char_rect.height().max(1.0);
                self.core.silhouette.hit_test_norm(u, v)
            });

            let menu_open = ctx.is_context_menu_open() || ctx.memory(|m| m.any_popup_open());

            let bubble_rect_candidate = self.core.bubble.as_ref().map(|_| {
                let bx = if char_rect.left() - BUBBLE_MAX_W - 8.0 >= screen.left() + 8.0 {
                    char_rect.left() - BUBBLE_MAX_W + 10.0
                } else {
                    (char_rect.right() - 10.0).min(screen.right() - BUBBLE_MAX_W - 8.0)
                };
                let by = (char_rect.top() + 10.0).clamp(screen.top() + 8.0, (screen.bottom() - 80.0).max(screen.top() + 8.0));
                Rect::from_min_size(Pos2::new(bx, by), Vec2::new(BUBBLE_MAX_W, 74.0))
            });

            MENU_ALLOW_ACTIVATE.store(menu_open, Ordering::Relaxed);
            if let Ok(mut hz) = self.hit.lock() {
                hz.win_origin_px = (self.work_area.0, self.work_area.1);
                hz.ppp = ppp;
                hz.char_rect = char_rect;
                hz.bubble_rect = bubble_rect_candidate;
                hz.dragging = self.drag.is_some();
                hz.menu_open = menu_open;
                hz.click_through = self.click_through;
            }

            let ctrl_down = unsafe { (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 };
            let click_locked = self.click_through && !ctrl_down && !menu_open;
            self.take_clothes(ctx);
            self.want_levels(ppp);
            self.take_levels(ctx);
            let hovered_interactive = !click_locked && sil_hit;
            if self.hwnd != 0 {
                let want_passthrough = !self
                    .hit
                    .lock()
                    .map(|hz| cur_px.is_some_and(|cur| hz.is_interactive_at_cursor(cur, ctrl_down)))
                    .unwrap_or(false);
                unsafe {
                    apply_overlay_styles(HWND(self.hwnd as *mut _), want_passthrough, self.work_area);
                }
            }

            if dragging_now {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if !click_locked && sil_hit && !menu_open {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }

            let cursor_gaze = cur_local.map(|p| {
                let eye = Pos2::new(char_rect.center().x, char_rect.top() + char_rect.height() * 0.21);
                let rel = (p - eye) / Vec2::new(screen.width().max(600.0) * 0.34, screen.height().max(500.0) * 0.34);
                (clamp(rel.x, -1.0, 1.0), clamp(-rel.y, -1.0, 1.0))
            });

            let phrases = *self.phrases();
            let period = self.core.tick(self.input, cursor_gaze, hovered_interactive, self.drag.is_some(), &phrases);
            if let Some(text) = self.core.take_said() {
                emit_event(&PetEvent::Said { text });
            }

            let painter = ctx.layer_painter(egui::LayerId::background());
            self.draw_character(&painter, char_rect, ppp);
            self.draw_particles(&painter, char_rect, 0.0);

            let resp = egui::Area::new(egui::Id::new("puni_dx12_pet_hit"))
                .order(egui::Order::Background)
                .fixed_pos(char_rect.min)
                .show(ctx, |ui| {
                    let (_, resp) = ui.allocate_exact_size(char_rect.size(), Sense::click_and_drag());
                    resp
                })
                .inner;

            let pressed_primary = ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary))
                || resp.drag_started_by(egui::PointerButton::Primary);
            if self.drag.is_none()
                && !just_finished_drag
                && !click_locked
                && sil_hit
                && !menu_open
                && pressed_primary
            {
                let cur = cur_px.unwrap_or((0, 0));
                self.drag = Some(DragState {
                    start_cursor_px: cur,
                    start_char_pos: char_pos_final,
                    last_pos: char_pos_final,
                    moved: false,
                });
            }

            let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
            if !click_locked && scroll_y.abs() > 0.1 && (sil_hit || resp.hovered()) {
                self.apply_scale(self.scale + scroll_y * 0.0022, screen);
            }

            if !click_locked && sil_hit && self.drag.is_none() {
                let norm = cur_local.map(|p| [
                    (p.x - char_rect.left()) / char_rect.width().max(1.0),
                    (p.y - char_rect.top()) / char_rect.height().max(1.0),
                ]);
                self.core.step_headpat_scrub(norm, char_rect.width(), char_rect.height(), &phrases);
            } else {
                self.core.step_headpat_scrub(None, char_rect.width(), char_rect.height(), &phrases);
            }

            if !just_finished_drag && self.drag.is_none() && !click_locked {
                if resp.double_clicked() {
                    self.core.trigger_dance(&phrases);
                } else if resp.clicked() && (self.input.speaking || self.input.listening) {
                    emit_event(&PetEvent::Hush);
                } else if resp.clicked() {
                    if let Some(p) = resp.interact_pointer_pos() {
                        let rx = (p.x - char_rect.left()) / char_rect.width().max(1.0);
                        let ry = (p.y - char_rect.top()) / char_rect.height().max(1.0);
                        self.core.handle_character_click(rx, ry, &phrases);
                    }
                }
            }

            let mut hide_now = false;
            let mut reset_now = false;
            let mut next_scale_opt = None;
            let mut next_outfit = None;
            resp.context_menu(|ui| {
                ui.set_min_width(198.0);
                if ui.checkbox(&mut self.click_through, phrases.click_through).changed() {
                    self.emit_prefs();
                    ui.close_menu();
                }
                let vi = self.lang.starts_with("vi");
                ui.menu_button(phrases.outfit, |ui| {
                    for o in Outfit::ALL {
                        if ui.selectable_label(self.outfit == o, o.label(vi)).clicked() {
                            next_outfit = Some(o);
                            ui.close_menu();
                        }
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    for (lbl, target_sc) in [("S", 0.70_f32), ("M", 1.00), ("L", 1.45), ("XL", 2.00), ("2XL", 2.65)] {
                        if ui.selectable_label((self.scale - target_sc).abs() < 0.12, lbl).clicked() {
                            next_scale_opt = Some(target_sc);
                            ui.close_menu();
                        }
                    }
                });
                if ui.checkbox(&mut self.core.show_mesh, phrases.show_mesh).changed() {
                    ui.close_menu();
                }
                if ui.button(phrases.reset_all).clicked() {
                    reset_now = true;
                    ui.close_menu();
                }
                if ui.button(phrases.hide).clicked() {
                    hide_now = true;
                    ui.close_menu();
                }
            });

            if let Some(o) = next_outfit {
                self.wear(ctx, o);
                self.core.trigger_wave(&phrases);
                self.emit_prefs();
            }
            if let Some(sc) = next_scale_opt {
                self.apply_scale(sc, screen);
            }
            if reset_now {
                self.scale = 1.0;
                self.click_through = false;
                let ch = BASE_HEIGHT_PT;
                let cw = ch * aspect;
                self.char_pos = Some(self.clamp_char_pos(self.default_char_pos(screen, cw, ch), screen, cw, ch));
                self.emit_prefs();
            }
            if hide_now {
                emit_event(&PetEvent::Hide);
            }

            if let (Some(bubble), Some(b_rect)) = (&self.core.bubble, bubble_rect_candidate) {
                let bg = if self.dark { Color32::from_rgba_unmultiplied(30, 30, 34, 242) } else { Color32::from_rgba_unmultiplied(255, 255, 255, 244) };
                let border = if self.dark { Color32::from_gray(72) } else { Color32::from_gray(205) };
                let fg = if self.dark { Color32::from_gray(238) } else { Color32::from_gray(28) };
                egui::Area::new(egui::Id::new("puni_dx12_pet_bubble"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(b_rect.min)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(bg)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(12.0)
                            .inner_margin(Margin::symmetric(10, 7))
                            .shadow(Shadow { offset: [0, 3], blur: 10, spread: 0, color: Color32::from_black_alpha(if self.dark { 85 } else { 28 }) })
                            .show(ui, |ui| {
                                ui.set_max_width(BUBBLE_MAX_W);
                                ui.label(RichText::new(&bubble.text).font(FontId::proportional(12.5)).color(fg));
                            });
                    });
            }

            ctx.request_repaint_after(period);
            if let Some(m) = &mut self.meter {
                m.frame(began);
            }
        }

        fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
            if self.hwnd != 0 {
                unsafe {
                    let _ = RemoveWindowSubclass(HWND(self.hwnd as *mut _), Some(overlay_subclass), SUBCLASS_ID);
                }
            }
        }
    }

    pub fn run() -> i32 {
        let wa = work_area_px();
        let dpi = system_dpi_scale();
        let logical_w = ((wa.2 - wa.0) as f32 / dpi).max(640.0);
        let logical_h = ((wa.3 - wa.1) as f32 / dpi).max(480.0);
        let logical_x = wa.0 as f32 / dpi;
        let logical_y = wa.1 as f32 / dpi;

        // `PUNI.exe mascot <outfit>`: dressed from the first frame.
        let outfit = std::env::args().nth(2).map_or_else(Outfit::default, |id| Outfit::from_id(&id));
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let _ = std::thread::Builder::new().name("puni-pet-stdin".into()).spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) => {
                        let t = l.trim();
                        if !t.is_empty() {
                            if let Ok(cmd) = serde_json::from_str::<HostCmd>(t) {
                                let is_quit = matches!(cmd, HostCmd::Quit);
                                let _ = tx.send(cmd);
                                if is_quit {
                                    break;
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(HostCmd::Quit);
        });

        let viewport = egui::ViewportBuilder::default()
            .with_title(PET_WINDOW_TITLE)
            .with_position([logical_x, logical_y])
            .with_inner_size([logical_w, logical_h])
            .with_decorations(false)
            .with_transparent(true)
            .with_active(false)
            .with_resizable(false)
            .with_taskbar(false)
            .with_always_on_top();

        let mut options = eframe::NativeOptions {
            viewport,
            renderer: eframe::Renderer::Wgpu,
            vsync: false,
            ..Default::default()
        };
        options.wgpu_options.direct_composition = true;
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
            setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
            let base = setup.device_descriptor.clone();
            setup.device_descriptor = Arc::new(move |adapter| {
                let mut desc = base(adapter);
                desc.memory_hints = eframe::wgpu::MemoryHints::MemoryUsage;
                desc.required_limits = eframe::wgpu::Limits {
                    max_non_sampler_bindings: 65_536,
                    ..desc.required_limits.clone()
                };
                desc
            });
        }

        let _ = eframe::egui_wgpu::winit::take_direct_composition_error();
        let res = eframe::run_native(
            PET_WINDOW_TITLE,
            options,
            Box::new(move |cc| Ok(Box::new(PetOverlayApp::new(cc, rx, wa, outfit)))),
        );
        if eframe::egui_wgpu::winit::take_direct_composition_error().is_some()
            || matches!(res, Err(eframe::Error::Wgpu(eframe::egui_wgpu::WgpuError::DirectComposition(_))))
        {
            emit_event(&PetEvent::FallbackInApp);
            return 1;
        }
        if res.is_err() {
            emit_event(&PetEvent::FallbackInApp);
            return 1;
        }
        0
    }
}

#[cfg(windows)]
pub fn run_mascot_overlay() -> i32 {
    win_overlay::run()
}

#[cfg(not(windows))]
pub fn run_mascot_overlay() -> i32 {
    1
}
