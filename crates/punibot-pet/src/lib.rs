//! DX12 DirectComposition Stationary Desktop Pet Overlay (`PUNI.exe mascot`).
//!
//! Renders on an unredirected `WS_EX_NOREDIRECTIONBITMAP` + `IDCompositionVisual` swapchain
//! statically covering the desktop work area. Dragging & zooming transform only GPU geometry —
//! the Win32 window never moves or resizes, eliminating drag trails and top-edge frame lines.
//!
//! Starting is careful, because a GPU or driver that cannot do this must never
//! leave an opaque black overlay over the desktop: the process is per-monitor
//! DPI aware before it measures the work area, draws on the GPU that drives the
//! primary display (low power first; `PUNIBOT_PET_GPU=low|high|warp|<name part>`
//! overrides), asks the device for little, and refuses a window whose
//! DirectComposition picture is not active. A start that fails before the first
//! frame tries the next adapter (the display's, the other hardware ones, then
//! WARP), and only then says why (`Error`) and asks the app to show her inside
//! (`FallbackInApp`). A GPU lost later says `Error { retry: true }` and exits, so
//! the host starts a new pet. Everything goes to stderr, which the host keeps in
//! `<data>/logs/mascot-pet.log`; a panic is reported there and as an `Error`.

#[cfg(windows)]
mod win_overlay {
    use eframe::egui::{
        self, Color32, FontData, FontFamily, FontId, Margin, Pos2, Rect, RichText, Sense, Shadow,
        Stroke, TextureHandle, TextureOptions, Vec2,
    };
    use eframe::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
    use eframe::wgpu;
    use punibot_mascot::{
        clamp, lerp, LoadedRigData, Mood, Move, MascotCore, MascotInput, MascotPhrases,
        Outfit, ParticleKind, BASE_HEIGHT_PT, PET_WINDOW_TITLE, SCALE_MAX, SCALE_MIN,
    };
    use serde::{Deserialize, Serialize};
    use std::io::{BufRead, Write};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, HMONITOR, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::UI::HiDpi::{
        GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        MDT_EFFECTIVE_DPI,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_RBUTTON};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, GetWindowLongPtrW, IsWindow, SetWindowLongPtrW,
        SetWindowPos, SystemParametersInfoW, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST, MA_NOACTIVATE, SPI_GETWORKAREA,
        SM_SWAPBUTTON, SPI_SETWORKAREA, SWP_FRAMECHANGED, SWP_NOACTIVATE, WM_DISPLAYCHANGE, WM_DPICHANGED,
        WM_MOUSEACTIVATE, WM_NCACTIVATE, WM_NCPAINT, WM_SETTINGCHANGE, WS_CAPTION, WS_EX_APPWINDOW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    };

    const SUBCLASS_ID: usize = 0x5055_4E49; // "PUNI"
    const BUBBLE_MAX_W: f32 = 196.0;

    /// The button that is the main one, as Windows' key states know it: they go by
    /// where the buttons are, while egui (and who swapped them) goes by what they do.
    fn main_button(swapped: bool) -> VIRTUAL_KEY {
        if swapped {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        }
    }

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

    #[derive(Debug, Clone, Deserialize)]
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
        /// The first frame is on screen: what draws her.
        Ready {
            adapter: String,
            backend: String,
            device_type: String,
            driver: String,
            dcomp: bool,
            /// The window in physical pixels.
            size: [u32; 2],
            scale: f32,
        },
        /// Something went wrong. `stage`: start (before the first frame), run
        /// (after it) or panic. `kind`: adapter, device, dcomp, lost, panic or
        /// other. `retry`: the GPU failed after she was on screen; start a new pet.
        Error {
            stage: &'static str,
            kind: &'static str,
            message: String,
            retry: bool,
        },
    }

    fn emit_event(ev: &PetEvent) {
        if let Ok(line) = serde_json::to_string(ev) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }

    // ---- Diagnostics: the log (stderr), the panic hook, wgpu's own messages ----

    /// "[pet 2026-12-19 16:05:01.123]" in local time.
    fn stamp() -> String {
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!(
            "[pet {:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}]",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
        )
    }

    static LOG_LINES: AtomicU32 = AtomicU32::new(0);
    /// A pet that warns every frame must not fill the disk.
    const LOG_MAX_LINES: u32 = 4000;

    /// Never `eprintln!`: it panics when the log cannot be written (a full
    /// disk), which would end the pet, and inside the panic hook abort it.
    fn log_line(text: std::fmt::Arguments<'_>) {
        let n = LOG_LINES.fetch_add(1, Ordering::Relaxed);
        if n < LOG_MAX_LINES {
            let _ = writeln!(std::io::stderr().lock(), "{} {text}", stamp());
        } else if n == LOG_MAX_LINES {
            let _ = writeln!(std::io::stderr().lock(), "{} (further lines of this run are dropped)", stamp());
        }
    }

    macro_rules! plog {
        ($($arg:tt)*) => { log_line(format_args!($($arg)*)) };
    }

    /// wgpu-hal's and eframe's warnings and errors ("SwapChain creation error",
    /// "ResizeBuffers failed", "Exiting because of error" …) carry the HRESULTs.
    struct PetLog;

    impl log::Log for PetLog {
        fn enabled(&self, m: &log::Metadata<'_>) -> bool {
            m.level() <= log::Level::Warn
        }
        fn log(&self, r: &log::Record<'_>) {
            if !self.enabled(r.metadata()) {
                return;
            }
            let text = r.args().to_string();
            // wgpu repeats on every start that DX12 is not all of WebGPU: not news.
            if r.target().starts_with("wgpu_core::instance")
                && (text.starts_with("Missing downlevel flags") || text.starts_with("DownlevelCapabilities"))
            {
                return;
            }
            log_line(format_args!("{} {}: {}", r.level(), r.target(), tidy(&text)));
        }
        fn flush(&self) {}
    }

    static PET_LOG: PetLog = PetLog;

    /// The first frame of this start is on screen.
    static READY: AtomicBool = AtomicBool::new(false);
    /// The GPU failed (device lost, or an error wgpu would have panicked on).
    static GPU_FAILED: AtomicBool = AtomicBool::new(false);
    static GPU_ERROR: Mutex<String> = Mutex::new(String::new());
    /// The window came up without its DirectComposition picture (refused before painting).
    static DCOMP_REFUSED: AtomicBool = AtomicBool::new(false);
    /// How many adapters the selector can choose from, and the one it chose.
    static ADAPTERS_TOTAL: AtomicUsize = AtomicUsize::new(0);
    static CHOSEN: Mutex<Option<wgpu::AdapterInfo>> = Mutex::new(None);
    /// The work area or the display changed: the overlay is laid over it again.
    static WORK_AREA_DIRTY: AtomicBool = AtomicBool::new(false);

    static GPU_FAILURES: AtomicU32 = AtomicU32::new(0);

    fn gpu_failed(text: String) {
        let text = text.trim().to_string();
        // A lost device makes every later call fail too: the first few say enough.
        match GPU_FAILURES.fetch_add(1, Ordering::Relaxed) {
            0..=2 => plog!("GPU failure: {text}"),
            3 => plog!("(more GPU failures follow)"),
            _ => {}
        }
        if let Ok(mut e) = GPU_ERROR.lock() {
            if e.is_empty() {
                *e = text;
            }
        }
        GPU_FAILED.store(true, Ordering::SeqCst);
    }

    fn panic_text(info: &std::panic::PanicHookInfo<'_>) -> String {
        let payload = info.payload();
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        match info.location() {
            Some(l) => format!("{msg} ({}:{})", l.file(), l.line()),
            None => msg,
        }
    }

    /// The panic hook (it runs before `panic = "abort"` ends the process) and the logger.
    fn install_diagnostics() {
        std::panic::set_hook(Box::new(|info| {
            let message = panic_text(info);
            log_line(format_args!("panic: {message}"));
            let lost = GPU_FAILED.load(Ordering::SeqCst);
            emit_event(&PetEvent::Error {
                stage: "panic",
                kind: if lost { "lost" } else { "panic" },
                message,
                retry: lost && READY.load(Ordering::SeqCst),
            });
        }));
        if log::set_logger(&PET_LOG).is_ok() {
            log::set_max_level(log::LevelFilter::Warn);
        }
    }

    /// "Windows build 22631.4602 (23H2)", read from the registry (GetVersionEx lies).
    fn windows_build() -> String {
        use windows::core::{w, PCWSTR};
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
        let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
        let text = |name: PCWSTR| -> String {
            let mut buf = [0u16; 64];
            let mut len = std::mem::size_of_val(&buf) as u32;
            let r = unsafe {
                RegGetValueW(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len))
            };
            if r.is_ok() {
                let n = (len as usize / 2).min(buf.len());
                String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').to_string()
            } else {
                String::new()
            }
        };
        let mut ubr = 0u32;
        let mut n = 4u32;
        let _ = unsafe {
            RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("UBR"), RRF_RT_REG_DWORD, None, Some((&mut ubr as *mut u32).cast()), Some(&mut n))
        };
        let version = text(w!("DisplayVersion"));
        format!("Windows build {}.{ubr}{}", text(w!("CurrentBuild")), if version.is_empty() { String::new() } else { format!(" ({version})") })
    }

    /// Vendored egui-wgpu words some errors in Chinese: the log and the app show them in English.
    fn tidy(text: &str) -> String {
        text.replace("DirectComposition 交换链错误：", "DirectComposition: ")
            .replace("当前适配器未使用 Direct3D 12", "the adapter does not use Direct3D 12")
            .replace("D3D11CreateDevice 未返回设备", "D3D11CreateDevice returned no device")
            .replace("交换链不支持预乘 alpha", "the swap chain has no premultiplied alpha")
            .replace("无法取得 Win32 窗口句柄", "no Win32 window handle")
            .replace('：', ": ")
    }

    fn describe(info: &wgpu::AdapterInfo) -> String {
        format!(
            "{} ({:?}, {:?}, vendor {:#06x}, device {:#06x}, driver {})",
            info.name,
            info.device_type,
            info.backend,
            info.vendor,
            info.device,
            format!("{} {}", info.driver, info.driver_info).trim()
        )
    }

    // ---- Failure injection (debug builds) ----

    /// Debug builds: `PUNIBOT_PET_FAIL=adapter|device|nodcomp[:n]` makes the first
    /// n starts (default: every start) fail that way: no adapter, a device that
    /// cannot be made, a window without DirectComposition. `panic|lost[:s]` panics
    /// or destroys the GPU device s seconds (default 3) after the first frame.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fail {
        Adapter,
        Device,
        NoDcomp,
        Panic,
        Lost,
    }

    fn dev_fail() -> Option<(Fail, u32)> {
        if !cfg!(debug_assertions) {
            return None;
        }
        let v = std::env::var("PUNIBOT_PET_FAIL").ok()?;
        let (kind, n) = match v.split_once(':') {
            Some((k, n)) => (k.trim().to_string(), n.trim().parse::<u32>().ok()),
            None => (v.trim().to_string(), None),
        };
        let kind = match kind.as_str() {
            "adapter" => Fail::Adapter,
            "device" => Fail::Device,
            "nodcomp" => Fail::NoDcomp,
            "panic" => Fail::Panic,
            "lost" => Fail::Lost,
            _ => return None,
        };
        let default = if matches!(kind, Fail::Panic | Fail::Lost) { 3 } else { u32::MAX };
        Some((kind, n.unwrap_or(default)))
    }

    /// The injected failure `kind` applies to start number `attempt` (from 0).
    fn fails(fail: Option<(Fail, u32)>, kind: Fail, attempt: usize) -> bool {
        matches!(fail, Some((k, n)) if k == kind && (attempt as u64) < n as u64)
    }

    // ---- DPI, the work area, the GPU ----

    /// Per-monitor v2 before anything is measured: otherwise Windows hands out
    /// scaled-down sizes at 125/150 % and the overlay is resized (its swap chain
    /// too) on the first frame. winit asks for the same later; that second call fails harmlessly.
    fn make_dpi_aware() {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    fn primary_monitor() -> HMONITOR {
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
    }

    /// The primary monitor's scale (1.0 = 96 dpi).
    fn primary_dpi_scale() -> f32 {
        let (mut x, mut y) = (96u32, 96u32);
        let ok = unsafe { GetDpiForMonitor(primary_monitor(), MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_ok();
        if ok && x > 0 {
            (x as f32 / 96.0).max(0.5)
        } else {
            1.0
        }
    }

    /// `PUNIBOT_PET_GPU`: which adapter to try first.
    #[derive(Clone, Debug, PartialEq)]
    enum GpuWish {
        /// The one that drives the primary display, low power first.
        Auto,
        Low,
        High,
        /// Windows' software renderer (Microsoft Basic Render Driver).
        Warp,
        /// The first adapter whose name holds these words.
        Named(String),
    }

    fn gpu_wish() -> GpuWish {
        let v = std::env::var("PUNIBOT_PET_GPU").unwrap_or_default().trim().to_lowercase();
        match v.as_str() {
            "" | "auto" => GpuWish::Auto,
            "low" => GpuWish::Low,
            "high" => GpuWish::High,
            "warp" | "cpu" => GpuWish::Warp,
            _ => GpuWish::Named(v),
        }
    }

    /// The monitors this DX12 adapter drives (none for the render-only GPU of a hybrid laptop).
    fn adapter_monitors(adapter: &wgpu::Adapter) -> Vec<isize> {
        let raw = unsafe {
            adapter.as_hal::<wgpu::hal::api::Dx12, _, _>(|hal| hal.map(|a| a.raw_dxgi_adapter().clone()))
        };
        let Some(raw) = raw else { return Vec::new() };
        (0..)
            .map_while(|i| unsafe { raw.EnumOutputs(i) }.ok())
            .filter_map(|output| unsafe { output.GetDesc() }.ok())
            .filter(|desc| desc.AttachedToDesktop.as_bool())
            .map(|desc| desc.Monitor.0 as isize)
            .collect()
    }

    /// The adapters in the order they are tried. By default the one that drives
    /// the primary display (rendering on another GPU and presenting across
    /// adapters is what hybrid laptops' drivers get wrong), then any that drives
    /// a display, integrated before discrete, and WARP last.
    fn rank_adapters(adapters: &[wgpu::Adapter], wish: &GpuWish) -> Vec<usize> {
        let primary = primary_monitor().0 as isize;
        let mut keyed: Vec<(usize, [bool; 5])> = adapters
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let info = a.get_info();
                let monitors = adapter_monitors(a);
                let cpu = info.device_type == wgpu::DeviceType::Cpu;
                let integrated = info.device_type == wgpu::DeviceType::IntegratedGpu;
                let discrete = info.device_type == wgpu::DeviceType::DiscreteGpu;
                let primary_display = monitors.contains(&primary);
                let any_display = !monitors.is_empty();
                let named = matches!(wish, GpuWish::Named(n) if info.name.to_lowercase().contains(n.as_str()));
                let key = match wish {
                    GpuWish::Warp => [cpu, primary_display, any_display, integrated, false],
                    GpuWish::High => [!cpu, discrete, primary_display, any_display, false],
                    GpuWish::Low => [!cpu, integrated, primary_display, any_display, false],
                    GpuWish::Auto | GpuWish::Named(_) => [named, !cpu, primary_display, any_display, integrated],
                };
                (i, key)
            })
            .collect();
        keyed.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        keyed.into_iter().map(|(i, _)| i).collect()
    }

    /// What the pet asks of the GPU (egui draws textured triangles): WebGPU's
    /// downlevel limits, a swap chain and textures up to 8192 px, a small
    /// descriptor heap. egui's defaults asked for more storage buffers than
    /// DX12 binding tier 1 cards have, and a 61 MB descriptor heap.
    fn small_limits(have: &wgpu::Limits) -> wgpu::Limits {
        let low = wgpu::Limits::downlevel_defaults();
        wgpu::Limits {
            max_texture_dimension_2d: have.max_texture_dimension_2d.min(8192),
            max_storage_buffers_per_shader_stage: low
                .max_storage_buffers_per_shader_stage
                .min(have.max_storage_buffers_per_shader_stage),
            max_storage_textures_per_shader_stage: low
                .max_storage_textures_per_shader_stage
                .min(have.max_storage_textures_per_shader_stage),
            max_non_sampler_bindings: have.max_non_sampler_bindings.min(65_536),
            ..low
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
            // The taskbar moved or changed size, a display was added or set to
            // another resolution or scale: `update` lays the overlay over the work area again.
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                WORK_AREA_DIRTY.store(true, Ordering::SeqCst);
                DefSubclassProc(hwnd, msg, wp, lp)
            }
            WM_SETTINGCHANGE if wp.0 as u32 == SPI_SETWORKAREA.0 => {
                WORK_AREA_DIRTY.store(true, Ordering::SeqCst);
                DefSubclassProc(hwnd, msg, wp, lp)
            }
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

    /// DWM's treatment of the overlay, set once while it is still hidden: no
    /// non-client area, no show/hide animation, not hidden by Peek, square
    /// corners, no border and no backdrop (Windows 11 adds the last three to
    /// every window; Windows 10 refuses some of these, which is fine).
    unsafe fn dwm_overlay(hwnd: HWND) {
        use windows::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMSBT_NONE, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
            DWMWA_EXCLUDED_FROM_PEEK, DWMWA_NCRENDERING_POLICY, DWMWA_SYSTEMBACKDROP_TYPE,
            DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWINDOWATTRIBUTE,
        };
        let set = |attr: DWMWINDOWATTRIBUTE, value: u32| {
            let _ = DwmSetWindowAttribute(hwnd, attr, (&value as *const u32).cast(), 4);
        };
        set(DWMWA_NCRENDERING_POLICY, DWMNCRP_DISABLED.0 as u32);
        set(DWMWA_TRANSITIONS_FORCEDISABLED, 1);
        set(DWMWA_EXCLUDED_FROM_PEEK, 1);
        set(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0 as u32);
        set(DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
        set(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE.0 as u32);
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
                        // A lost GPU or a new work area is handled in `update`: wake it.
                        if GPU_FAILED.load(Ordering::Relaxed) || WORK_AREA_DIRTY.load(Ordering::Relaxed) {
                            ctx.request_repaint();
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
        shared: Arc<Shared>,
        /// The newest settings from the host, given again to a pet made after a failed start.
        replay: Option<HostCmd>,
        hwnd: isize,
        work_area: (i32, i32, i32, i32),
        hit: Arc<Mutex<HitZones>>,
        watcher_started: bool,
        meter: Option<FrameMeter>,
        /// Frames begun (`Ready` is sent when the second begins: the first is on screen).
        frames: u32,
        ready_at: Option<Instant>,
        /// The adapter that draws her.
        gpu: Option<wgpu::AdapterInfo>,
        /// The shortest time between frames: WARP draws on the CPU, 30 a second is plenty.
        min_frame: Option<Duration>,
        last_frame: Option<Instant>,
        /// Debug builds: an injected failure after the first frame (`PUNIBOT_PET_FAIL`).
        fail: Option<(Fail, u32)>,
        device: Option<wgpu::Device>,
    }

    /// What every start of the pet in this process shares.
    struct Shared {
        /// Commands from the host (stdin).
        rx: Mutex<mpsc::Receiver<HostCmd>>,
        /// The newest `Sync`, given again to a pet made after a failed start.
        last_sync: Mutex<Option<HostCmd>>,
        /// The host said Quit (or closed stdin): no further start.
        quit: AtomicBool,
    }

    impl PetOverlayApp {
        fn new(
            cc: &eframe::CreationContext<'_>,
            shared: Arc<Shared>,
            work_area: (i32, i32, i32, i32),
            outfit: Outfit,
            fail: Option<(Fail, u32)>,
        ) -> Self {
            let mut device = None;
            let gpu = cc.wgpu_render_state.as_ref().map(|rs| {
                let info = rs.adapter.get_info();
                plog!("drawing on {}", describe(&info));
                for a in &rs.available_adapters {
                    plog!("  adapter present: {}", describe(&a.get_info()));
                }
                // Without these, wgpu panics on any error outside an error scope
                // (a lost device among them) and the process aborts: now the next
                // `update` closes the window and the host starts a new pet.
                rs.device.on_uncaptured_error(Box::new(|e| gpu_failed(format!("wgpu error: {e}"))));
                rs.device.set_device_lost_callback(|reason, msg| gpu_failed(format!("device lost ({reason:?}) {msg}")));
                if fail.is_some() {
                    device = Some(rs.device.clone());
                }
                info
            });
            let min_frame = gpu
                .as_ref()
                .filter(|i| i.device_type == wgpu::DeviceType::Cpu)
                .map(|_| Duration::from_millis(33));
            let replay = shared.last_sync.lock().ok().and_then(|s| s.clone());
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
                shared,
                replay,
                hwnd: 0,
                work_area,
                hit,
                watcher_started: false,
                meter: FrameMeter::new(),
                frames: 0,
                ready_at: None,
                gpu,
                min_frame,
                last_frame: None,
                fail,
                device,
            }
        }

        /// After the first frame is on screen: `Ready` says what draws her.
        fn report_ready(&mut self, ctx: &egui::Context) {
            READY.store(true, Ordering::SeqCst);
            self.ready_at = Some(Instant::now());
            let ppp = ctx.pixels_per_point();
            let screen = ctx.screen_rect();
            let size = [(screen.width() * ppp).round() as u32, (screen.height() * ppp).round() as u32];
            let dcomp = eframe::egui_wgpu::winit::direct_composition_active(self.hwnd);
            let info = self.gpu.clone().unwrap_or_else(|| wgpu::AdapterInfo {
                name: String::new(),
                vendor: 0,
                device: 0,
                device_type: wgpu::DeviceType::Other,
                driver: String::new(),
                driver_info: String::new(),
                backend: wgpu::Backend::Dx12,
            });
            plog!("on screen: {size:?} px at scale {ppp}, work area {:?}, DirectComposition {dcomp}", self.work_area);
            emit_event(&PetEvent::Ready {
                adapter: info.name.clone(),
                backend: format!("{:?}", info.backend),
                device_type: format!("{:?}", info.device_type),
                driver: format!("{} {}", info.driver, info.driver_info).trim().to_string(),
                dcomp,
                size,
                scale: ppp,
            });
        }

        /// Debug builds: the failure asked for by `PUNIBOT_PET_FAIL=panic|lost[:s]`, s seconds after `Ready`.
        fn inject_failure(&mut self) {
            let (Some((kind, secs)), Some(at)) = (self.fail, self.ready_at) else { return };
            if at.elapsed() < Duration::from_secs(secs as u64) {
                return;
            }
            match kind {
                Fail::Panic => panic!("PUNIBOT_PET_FAIL=panic: a panic for the test"),
                Fail::Lost => {
                    if let Some(device) = self.device.take() {
                        plog!("PUNIBOT_PET_FAIL=lost: destroying the device");
                        device.destroy();
                        // The lost-device callback runs when wgpu next looks at the device.
                        let _ = device.poll(wgpu::Maintain::Poll);
                    }
                }
                _ => {}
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
            let mut cmds: Vec<HostCmd> = self.replay.take().into_iter().collect();
            if let Ok(rx) = self.shared.rx.lock() {
                cmds.extend(rx.try_iter());
            }
            for cmd in cmds {
                if matches!(cmd, HostCmd::Sync { .. }) {
                    if let Ok(mut last) = self.shared.last_sync.lock() {
                        *last = Some(cmd.clone());
                    }
                }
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
            // Software rendering (WARP): at most 30 frames a second.
            if let Some(min) = self.min_frame {
                if let Some(gap) = self.last_frame.map(|t| t.elapsed()).filter(|gap| *gap < min) {
                    std::thread::sleep(min - gap);
                }
                self.last_frame = Some(Instant::now());
            }
            let began = Instant::now();
            // The GPU is gone (or wgpu reported an error): close; `run` tells the host.
            if GPU_FAILED.load(Ordering::SeqCst) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            self.frames = self.frames.saturating_add(1);
            if self.frames == 2 && self.ready_at.is_none() {
                self.report_ready(ctx);
            }
            if cfg!(debug_assertions) {
                self.inject_failure();
            }
            if self.hwnd != 0 && WORK_AREA_DIRTY.swap(false, Ordering::SeqCst) {
                // Laid over the (new) work area: only a real change resizes the swap chain.
                let wa = work_area_px();
                plog!("display or work area changed: {:?} -> {wa:?} px, scale {}", self.work_area, primary_dpi_scale());
                self.work_area = wa;
                let (wl, wt, wr, wb) = wa;
                unsafe {
                    let _ = SetWindowPos(HWND(self.hwnd as *mut _), HWND_TOPMOST, wl, wt, wr - wl, wb - wt, SWP_NOACTIVATE);
                }
            }
            if self.hwnd == 0 {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                if let Ok(h) = frame.window_handle() {
                    if let RawWindowHandle::Win32(w) = h.as_raw() {
                        self.hwnd = w.hwnd.get();
                        let hwnd = HWND(self.hwnd as *mut _);
                        let (wl, wt, wr, wb) = self.work_area;
                        unsafe {
                            let _ = SetWindowSubclass(hwnd, Some(overlay_subclass), SUBCLASS_ID, 0);
                            // The window is still hidden (eframe shows it after the first frame).
                            dwm_overlay(hwnd);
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
            let lbutton_down = unsafe {
                let button = main_button(GetSystemMetrics(SM_SWAPBUTTON) != 0);
                (GetAsyncKeyState(button.0 as i32) as u16 & 0x8000) != 0
            };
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

    /// What a start's error was, for the host: adapter, device, dcomp or other.
    fn kind_of(e: &eframe::Error) -> &'static str {
        use eframe::egui_wgpu::WgpuError as W;
        match e {
            eframe::Error::Wgpu(W::NoSuitableAdapterFound(_)) => "adapter",
            eframe::Error::Wgpu(W::RequestDeviceError(_)) => "device",
            eframe::Error::Wgpu(W::DirectComposition(_)) => "dcomp",
            eframe::Error::AppCreation(_) if DCOMP_REFUSED.load(Ordering::SeqCst) => "dcomp",
            _ => "other",
        }
    }

    pub fn run() -> i32 {
        install_diagnostics();
        make_dpi_aware();
        let fail = dev_fail();
        let wish = gpu_wish();

        // `PUNI.exe mascot <outfit>`: dressed from the first frame.
        let outfit = std::env::args().nth(2).map_or_else(Outfit::default, |id| Outfit::from_id(&id));
        let (tx, rx) = mpsc::channel::<HostCmd>();
        let shared = Arc::new(Shared { rx: Mutex::new(rx), last_sync: Mutex::new(None), quit: AtomicBool::new(false) });
        let reader = Arc::clone(&shared);
        let _ = std::thread::Builder::new().name("puni-pet-stdin".into()).spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) => {
                        let t = l.trim();
                        if !t.is_empty() {
                            if let Ok(cmd) = serde_json::from_str::<HostCmd>(t) {
                                let is_quit = matches!(cmd, HostCmd::Quit);
                                if is_quit {
                                    // Before the pet can see it: a start that ends because of
                                    // it must not count as failed (and try the next adapter).
                                    reader.quit.store(true, Ordering::SeqCst);
                                }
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
            reader.quit.store(true, Ordering::SeqCst);
            let _ = tx.send(HostCmd::Quit);
        });

        plog!(
            "start: PUNI {} pid {}, {}, outfit {}, GPU wish {wish:?}{}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            windows_build(),
            outfit.id(),
            fail.map(|f| format!(", injected failure {f:?}")).unwrap_or_default()
        );

        // Starts that fail before the first frame try the next adapter.
        let mut tried: Vec<String> = Vec::new();
        let mut attempt = 0usize;
        loop {
            READY.store(false, Ordering::SeqCst);
            GPU_FAILED.store(false, Ordering::SeqCst);
            GPU_FAILURES.store(0, Ordering::Relaxed);
            DCOMP_REFUSED.store(false, Ordering::SeqCst);
            WORK_AREA_DIRTY.store(false, Ordering::SeqCst);
            if let Ok(mut e) = GPU_ERROR.lock() {
                e.clear();
            }
            if let Ok(mut c) = CHOSEN.lock() {
                *c = None;
            }
            let _ = eframe::egui_wgpu::winit::take_direct_composition_error();
            let wa = work_area_px();
            let dpi = primary_dpi_scale();
            plog!("attempt {}: work area {wa:?} px, scale {dpi}", attempt + 1);

            let options = pet_options(wa, dpi, attempt, &wish, fail);
            let s = Arc::clone(&shared);
            let res = eframe::run_native(
                PET_WINDOW_TITLE,
                options,
                Box::new(move |cc| {
                    // Without its DirectComposition picture the window would be an
                    // opaque black sheet over the desktop: refuse it before anything is painted.
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
                        Ok(RawWindowHandle::Win32(w)) => w.hwnd.get(),
                        _ => 0,
                    };
                    if !eframe::egui_wgpu::winit::direct_composition_active(hwnd) {
                        DCOMP_REFUSED.store(true, Ordering::SeqCst);
                        let why = eframe::egui_wgpu::winit::take_direct_composition_error()
                            .unwrap_or_else(|| "it is not active for the window".into());
                        return Err(format!("no DirectComposition: {}", tidy(&why)).into());
                    }
                    Ok(Box::new(PetOverlayApp::new(cc, s, wa, outfit, fail)))
                }),
            );
            let dcomp_error = eframe::egui_wgpu::winit::take_direct_composition_error().map(|e| tidy(&e));
            let gpu_error = GPU_FAILED
                .load(Ordering::SeqCst)
                .then(|| GPU_ERROR.lock().map(|e| e.clone()).unwrap_or_default());
            let error = res.as_ref().err().map(|e| tidy(&e.to_string()));

            if READY.load(Ordering::SeqCst) {
                // She was on screen: the GPU failed since (device lost, a driver
                // update, sleep, a display change). The host starts a new pet.
                let kind = if gpu_error.is_some() { "lost" } else { res.as_ref().err().map_or("other", kind_of) };
                return match gpu_error.or(error) {
                    Some(why) => {
                        plog!("stopped after the first frame: {why}");
                        emit_event(&PetEvent::Error { stage: "run", kind, message: why, retry: true });
                        3
                    }
                    None => {
                        plog!("closed");
                        0
                    }
                };
            }
            if shared.quit.load(Ordering::SeqCst) && gpu_error.is_none() {
                plog!("told to quit while starting");
                return 0;
            }
            let kind = match &res {
                Err(e) => kind_of(e),
                Ok(()) if gpu_error.is_some() => "device",
                Ok(()) => "other",
            };
            let why = gpu_error.or(error).unwrap_or_else(|| "the window closed before its first frame".into());
            let adapter = CHOSEN
                .lock()
                .ok()
                .and_then(|c| c.clone())
                .map(|i| format!("{} ({:?})", i.name, i.device_type))
                .unwrap_or_else(|| "no adapter".into());
            let mut line = format!("{adapter}: {why}");
            if let Some(d) = dcomp_error.filter(|d| !line.contains(d.as_str())) {
                line.push_str(&format!("; DirectComposition: {d}"));
            }
            plog!("attempt {} failed: {line}", attempt + 1);
            tried.push(line);
            let total = ADAPTERS_TOTAL.load(Ordering::SeqCst);
            if attempt + 1 < total {
                attempt += 1;
                continue;
            }
            let message = tried.join(" | ");
            plog!("giving up after {} attempt(s): the mascot goes back into the app", tried.len());
            emit_event(&PetEvent::Error { stage: "start", kind, message, retry: false });
            emit_event(&PetEvent::FallbackInApp);
            return 1;
        }
    }

    /// The window and the GPU setup of start number `attempt` (from 0).
    fn pet_options(
        wa: (i32, i32, i32, i32),
        dpi: f32,
        attempt: usize,
        wish: &GpuWish,
        fail: Option<(Fail, u32)>,
    ) -> eframe::NativeOptions {
        // Logical sizes that winit turns back into exactly the work area's pixels
        // (the process is per-monitor DPI aware and `dpi` is the primary monitor's).
        let logical_w = ((wa.2 - wa.0) as f32 / dpi).max(640.0);
        let logical_h = ((wa.3 - wa.1) as f32 / dpi).max(480.0);
        let logical_x = wa.0 as f32 / dpi;
        let logical_y = wa.1 as f32 / dpi;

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
        options.wgpu_options.direct_composition = !fails(fail, Fail::NoDcomp, attempt);
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
            // DX12 only (`WGPU_BACKEND` is ignored): DirectComposition needs it.
            setup.instance_descriptor.backends = wgpu::Backends::DX12;
            setup.power_preference =
                if *wish == GpuWish::High { wgpu::PowerPreference::HighPerformance } else { wgpu::PowerPreference::LowPower };
            let wish = wish.clone();
            let no_adapter = fails(fail, Fail::Adapter, attempt);
            setup.native_adapter_selector = Some(Arc::new(move |adapters: &[wgpu::Adapter], _surface: Option<&wgpu::Surface<'_>>| {
                let order = rank_adapters(adapters, &wish);
                ADAPTERS_TOTAL.store(order.len(), Ordering::SeqCst);
                if no_adapter {
                    return Err("PUNIBOT_PET_FAIL=adapter: no adapter for the test".into());
                }
                let Some(&index) = order.get(attempt) else {
                    return Err(format!("no DX12 adapter left to try ({} in all)", order.len()));
                };
                let adapter = adapters[index].clone();
                if let Ok(mut c) = CHOSEN.lock() {
                    *c = Some(adapter.get_info());
                }
                plog!("trying {}", describe(&adapter.get_info()));
                Ok(adapter)
            }));
            let base = setup.device_descriptor.clone();
            let no_device = fails(fail, Fail::Device, attempt);
            setup.device_descriptor = Arc::new(move |adapter| {
                let mut desc = base(adapter);
                desc.memory_hints = wgpu::MemoryHints::MemoryUsage;
                desc.required_limits = small_limits(&adapter.limits());
                if no_device {
                    // More than any GPU has: request_device fails.
                    desc.required_limits.max_texture_dimension_2d = u32::MAX;
                }
                desc
            });
        }
        options
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Left-handed people swap the buttons: they drag her with the right one.
        #[test]
        fn she_is_dragged_with_the_main_button() {
            assert!(main_button(false) == VK_LBUTTON);
            assert!(main_button(true) == VK_RBUTTON);
        }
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
