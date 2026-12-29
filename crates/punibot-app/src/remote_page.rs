//! Settings → Remote and the chat header's quick Remote QR popover.
//!
//! Lets the owner enable PUNI Remote (local LAN HTTPS/WSS server with pinned
//! self-signed TLS and UDP discovery), scan a time-limited pairing QR code
//! from the Android app, manage paired phones, check/open the Windows Firewall
//! rule, and adjust network or certificate settings.

use eframe::egui::{self, Color32, RichText, Stroke};
use punibot_core::config::save_config;
use punibot_core::remote::{self, DeviceInfo, FirewallState, PairingCode, Settings, Status, DEFAULT_PORT};
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::Lang;
use crate::icons::{self, Icon};
use crate::style;

crate::tr_table! {
    pub struct RemoteTr ("remote") {
        nav: "Điều khiển từ xa", "Remote";
        subtitle: "Kết nối điện thoại Android trong cùng mạng LAN để điều khiển PUNI an toàn.", "Connect your Android phone on the same LAN to control PUNI securely.";
        status_title: "Trạng thái & Bật nhanh", "Status & Quick Toggle";
        enable: "Bật điều khiển từ xa", "Enable remote control";
        enable_help: "Mở máy chủ HTTPS/WSS nội bộ có mã hoá TLS ghim chứng chỉ để điện thoại ghép đôi qua mã QR.", "Starts a local HTTPS/WSS server with certificate-pinned TLS for QR pairing.";
        state_running: "Đang chạy", "Running";
        state_stopped: "Đã tắt", "Stopped";
        state_starting: "Đang khởi động…", "Starting…";
        state_error: "Lỗi", "Error";
        address_label: "Địa chỉ LAN", "LAN address";
        no_lan_ip: "Không tìm thấy địa chỉ IPv4 nội bộ", "No local IPv4 address found";
        connected_label: "Điện thoại đang kết nối", "Connected phones";
        connected_count: "{n} đang kết nối", "{n} connected";
        firewall_label: "Tường lửa Windows", "Windows Firewall";
        firewall_open: "Đã mở (cổng {p})", "Open (port {p})";
        firewall_closed: "Đang chặn (cổng {p})", "Blocked (port {p})";
        firewall_wide: "Mở quá rộng (cổng {p})", "Open too widely (port {p})";
        firewall_wide_help: "Quy tắc của bản PUNI cũ mở cổng này cho mọi chương trình và mọi máy. Bấm \"Thu hẹp lại\" để chỉ PUNI và máy trong cùng mạng dùng được.", "The rule of an earlier PUNI opens this port for every program and every device. \"Narrow it\" leaves it to PUNI and to devices on the same network.";
        firewall_narrow_btn: "Thu hẹp lại", "Narrow it";
        firewall_unknown: "Chưa rõ", "Unknown";
        firewall_checking: "Đang kiểm tra…", "Checking…";
        firewall_open_btn: "Mở tường lửa", "Open firewall";
        firewall_opening: "Đang mở…", "Opening…";
        firewall_opened_ok: "Đã mở cổng {p}, chỉ cho PUNI và chỉ cho máy trong cùng mạng. Điện thoại đi qua VPN (như Tailscale) sẽ không vào được.", "Opened port {p}, for PUNI only and only for devices on the same network. A phone that comes in through a VPN (such as Tailscale) cannot connect.";
        firewall_close_btn: "Đóng lại", "Close it again";
        firewall_closed_ok: "Đã gỡ quy tắc tường lửa của cổng {p}.", "Removed the firewall rule for port {p}.";
        refresh: "Làm mới", "Refresh";
        qr_title: "Ghép đôi bằng mã QR", "QR Pairing";
        qr_help: "Mở PUNI Remote trên Android (cùng mạng Wi-Fi) và quét mã dưới đây để ghép đôi.", "Open PUNI Remote on Android (same Wi-Fi) and scan this code to pair.";
        qr_waiting: "Đang chuẩn bị máy chủ ghép đôi…", "Preparing pairing server…";
        qr_unavailable: "Chưa có mã ghép đôi. Bấm \"Tạo mã mới\" để thử lại.", "No pairing code yet. Click \"New code\" to try again.";
        qr_expires_in: "Hết hạn sau {t}", "Expires in {t}";
        new_code: "Tạo mã mới", "New code";
        copy_link: "Sao chép liên kết", "Copy link";
        copied: "Đã sao chép", "Copied";
        copy: "Sao chép", "Copy";
        manual_details: "Thông tin nhập thủ công", "Manual connection details";
        detail_endpoint: "Địa chỉ (IP:Cổng)", "Address (IP:Port)";
        detail_code: "Mã ghép đôi", "Pairing code";
        detail_fingerprint: "Dấu vân tay SHA-256", "SHA-256 fingerprint";
        devices_title: "Thiết bị đã ghép đôi", "Paired devices";
        devices_help: "Thu hồi sẽ ngắt kết nối ngay lập tức và vô hiệu hoá mã truy cập của thiết bị đó.", "Revoking disconnects the phone immediately and invalidates its token.";
        no_devices: "Chưa có thiết bị nào được ghép đôi.", "No paired devices yet.";
        online: "Trực tuyến", "Online";
        offline: "Ngoại tuyến", "Offline";
        last_seen: "Lần cuối: {t}", "Last seen: {t}";
        paired_at: "Ghép đôi: {t}", "Paired: {t}";
        revoke: "Thu hồi", "Revoke";
        revoke_failed: "Không thể thu hồi thiết bị này.", "Could not revoke this device.";
        devices_unsaved: "Chưa ghi được danh sách điện thoại vào đĩa (có thể một chương trình khác đang giữ tệp devices.json). PUNI đang thử lại; nếu tắt PUNI ngay bây giờ, điện thoại vừa thu hồi có thể vào lại được.", "The list of phones could not be saved yet (another program may be holding devices.json). PUNI keeps trying; if you quit PUNI right now, a phone you have just revoked may get back in.";
        time_just_now: "vừa xong", "just now";
        time_mins_ago: "{n} phút trước", "{n}m ago";
        time_hours_ago: "{n} giờ trước", "{n}h ago";
        time_days_ago: "{n} ngày trước", "{n}d ago";
        network_title: "Mạng & Bảo mật", "Network & Security";
        network_help: "Thay đổi cổng, tên hiển thị và tìm kiếm LAN có hiệu lực khi bấm Lưu bên dưới.", "Changes to port, display name, and LAN discovery apply when you press Save below.";
        port_label: "Cổng HTTPS/WSS", "HTTPS/WSS port";
        port_invalid: "Cổng phải từ 1 đến 65535.", "Port must be between 1 and 65535.";
        device_name_label: "Tên máy tính", "PC display name";
        device_name_hint: "Để trống để dùng tên máy Windows", "Leave empty to use Windows hostname";
        discoverable_label: "Cho phép tự tìm thấy trong mạng LAN (UDP)", "Allow LAN auto-discovery (UDP)";
        cert_label: "Chứng chỉ TLS tự ký", "Self-signed TLS certificate";
        cert_help: "PUNI dùng chứng chỉ riêng được ghim dấu vân tay SHA-256 trên điện thoại. Tạo lại nếu nghi ngờ lộ khoá.", "PUNI uses a private certificate pinned by SHA-256 fingerprint on phones. Regenerate if you suspect key exposure.";
        regen_cert: "Tạo lại chứng chỉ TLS", "Regenerate TLS certificate";
        regen_cert_warn: "Tất cả điện thoại đã ghép đôi sẽ bị ngắt kết nối và cần quét lại mã QR mới.", "All paired phones will be disconnected and must scan a new QR code.";
        regen_cert_confirm: "Tạo lại", "Regenerate";
        regen_cert_busy: "Đang tạo lại…", "Regenerating…";
        regen_cert_ok: "Đã tạo chứng chỉ TLS mới. Hãy quét lại mã QR trên điện thoại.", "Generated a new TLS certificate. Scan the new QR code on your phone.";
        cancel: "Huỷ", "Cancel";
        quick_title: "PUNI Remote", "PUNI Remote";
        quick_disabled_help: "Bật để kết nối điện thoại Android trên cùng mạng Wi-Fi bằng mã QR.", "Enable to connect your Android phone on the same Wi-Fi using a QR code.";
        quick_enable_btn: "Bật điều khiển từ xa", "Enable remote";
        quick_open_settings: "Mở cài đặt", "Open settings";
        quick_manage: "Quản lý thiết bị & Cài đặt…", "Manage devices & settings…";
        quick_tip_off: "Điều khiển từ xa: đang tắt", "Remote control: off";
        quick_tip_on: "Điều khiển từ xa: đang chờ kết nối", "Remote control: listening";
        quick_tip_connected: "Điều khiển từ xa: {n} điện thoại đang kết nối", "Remote control: {n} phone(s) connected";
    }
}

/// Format a SHA-256 hex fingerprint into readable 4-character groups.
fn format_fingerprint(fp: &str) -> String {
    let hex: String = fp.chars().filter(|c| c.is_ascii_hexdigit()).flat_map(|c| c.to_uppercase()).collect();
    if hex.is_empty() {
        return fp.trim().to_string();
    }
    let mut out = String::with_capacity(hex.len() + hex.len() / 4);
    for (i, ch) in hex.chars().enumerate() {
        if i > 0 {
            if i % 32 == 0 {
                out.push('\n');
            } else if i % 4 == 0 {
                out.push(' ');
            }
        }
        out.push(ch);
    }
    out
}

/// Format a countdown duration in seconds as `MM:SS`.
fn format_countdown(secs: u64) -> String {
    let m = secs / 60;
    let s = secs % 60;
    format!("{m:02}:{s:02}")
}

/// Relative timestamp text for device last-seen and pairing times.
fn relative_time(ms: i64, now_ms: i64, tr: &RemoteTr) -> String {
    if ms <= 0 {
        return "—".to_string();
    }
    let diff_s = ((now_ms - ms).max(0) / 1000) as u64;
    if diff_s < 45 {
        tr.time_just_now.to_string()
    } else if diff_s < 3600 {
        tr.time_mins_ago.replace("{n}", &(diff_s / 60).max(1).to_string())
    } else if diff_s < 86_400 {
        tr.time_hours_ago.replace("{n}", &(diff_s / 3600).max(1).to_string())
    } else {
        tr.time_days_ago.replace("{n}", &(diff_s / 86_400).max(1).to_string())
    }
}

/// Draw `data` as a crisp QR code on a white quiet-zone card so phone cameras
/// scan reliably in both Light and Dark themes.
pub fn draw_qr(ui: &mut egui::Ui, data: &str, size: f32) {
    let p = *style::palette(ui);
    let pad = 6.0_f32;
    let frame = egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, if ui.visuals().dark_mode { Color32::from_rgb(0xE6, 0xE6, 0xE2) } else { p.border }))
        .corner_radius(10)
        .inner_margin(egui::Margin::same(6));
    frame.show(ui, |ui| {
        let Ok(code) = qrcode::QrCode::new(data.as_bytes()) else {
            ui.set_min_size(egui::vec2((size - pad * 2.0).max(80.0), (size - pad * 2.0).max(80.0)));
            ui.add(egui::Label::new(RichText::new(data).monospace().size(11.0).color(Color32::BLACK)).selectable(true).wrap());
            return;
        };
        let n = code.width();
        let colors = code.to_colors();
        let quiet: usize = 4;
        let total = (n + 2 * quiet) as f32;
        let inner = (size - pad * 2.0).max(80.0);
        let cell = (inner / total).floor().max(2.0);
        let side = cell * total;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 4.0, Color32::WHITE);
        for y in 0..n {
            for x in 0..n {
                if colors[y * n + x] == qrcode::Color::Dark {
                    let min = rect.min + egui::vec2((x + quiet) as f32 * cell, (y + quiet) as f32 * cell);
                    painter.rect_filled(egui::Rect::from_min_size(min, egui::vec2(cell, cell)), 0.0, Color32::BLACK);
                }
            }
        }
    });
}

/// Apply `enabled` directly to the live config and trigger `remote::sync`.
fn apply_enabled_live(
    rt: &Runtime,
    state: &Arc<AppState>,
    ctx: &egui::Context,
    enabled: bool,
    busy: Arc<Mutex<bool>>,
    err_out: Arc<Mutex<Option<String>>>,
) {
    {
        let mut b = busy.lock().unwrap();
        if *b {
            return;
        }
        *b = true;
    }
    *err_out.lock().unwrap() = None;
    let st = state.clone();
    let ctx = ctx.clone();
    rt.spawn(async move {
        let save_res = {
            let mut live = st.config.write().await;
            let mut r = Settings::from_config(&live);
            r.enabled = enabled;
            r.write(&mut live);
            save_config(&live).map_err(|e| e.to_string())
        };
        if let Err(e) = save_res {
            *err_out.lock().unwrap() = Some(e);
        } else {
            remote::sync(&st).await;
        }
        *busy.lock().unwrap() = false;
        ctx.request_repaint();
    });
}

/// Cached async result for Windows Firewall status and actions.
#[derive(Default)]
struct FirewallCache {
    port: u16,
    state: Option<FirewallState>,
    checked_at: Option<Instant>,
    checking: bool,
    opening: bool,
    note: Option<(String, bool)>,
}

/// State of the Settings → Remote page.
pub struct RemotePage {
    pub port_text: String,
    fw: Arc<Mutex<FirewallCache>>,
    toggle_busy: Arc<Mutex<bool>>,
    toggle_err: Arc<Mutex<Option<String>>>,
    copied_key: Option<(&'static str, Instant)>,
    confirm_regen_cert: bool,
    cert_busy: Arc<Mutex<bool>>,
    cert_note: Arc<Mutex<Option<(String, bool)>>>,
    device_note: Option<(String, bool)>,
    pairing: Option<PairingCode>,
    lan_ips_cache: (Option<Instant>, Vec<String>),
}

impl RemotePage {
    pub fn new(settings: &Settings) -> Self {
        Self {
            port_text: settings.port.to_string(),
            fw: Arc::new(Mutex::new(FirewallCache::default())),
            toggle_busy: Arc::new(Mutex::new(false)),
            toggle_err: Arc::new(Mutex::new(None)),
            copied_key: None,
            confirm_regen_cert: false,
            cert_busy: Arc::new(Mutex::new(false)),
            cert_note: Arc::new(Mutex::new(None)),
            device_note: None,
            pairing: None,
            lan_ips_cache: (None, Vec::new()),
        }
    }

    /// Validate and parse `port_text`, writing it into `settings.port`.
    pub fn commit(&self, settings: &mut Settings, lang: &Lang) -> Result<(), String> {
        let tr = RemoteTr::get(lang);
        let port = self.port_text.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| tr.port_invalid.to_string())?;
        settings.port = port;
        settings.device_name = settings.device_name.trim().to_string();
        Ok(())
    }

    fn refresh_lan_ips(&mut self) -> Vec<String> {
        let stale = self.lan_ips_cache.0.is_none_or(|t| t.elapsed() > Duration::from_secs(10));
        if stale {
            self.lan_ips_cache = (Some(Instant::now()), remote::lan_ipv4s());
        }
        self.lan_ips_cache.1.clone()
    }

    fn ensure_firewall_checked(&self, ctx: &egui::Context, port: u16, force: bool) {
        let should_spawn = {
            let mut fw = self.fw.lock().unwrap();
            let port_changed = fw.port != port;
            let stale = fw.checked_at.is_none_or(|t| t.elapsed() > Duration::from_secs(30));
            if !fw.checking && (force || port_changed || stale) {
                fw.port = port;
                fw.checking = true;
                if port_changed {
                    fw.state = None;
                    fw.note = None;
                }
                true
            } else {
                false
            }
        };
        if !should_spawn {
            return;
        }
        let cache = self.fw.clone();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().name("puni-fw-check".into()).spawn(move || {
            let st = remote::firewall_status(port);
            let mut fw = cache.lock().unwrap();
            if fw.port == port {
                fw.state = Some(st);
                fw.checked_at = Some(Instant::now());
            }
            fw.checking = false;
            ctx.request_repaint();
        });
    }

    /// Opens the port in the firewall, or closes it again.
    fn change_firewall(&self, ctx: &egui::Context, port: u16, open: bool, ok_msg: String) {
        {
            let mut fw = self.fw.lock().unwrap();
            if fw.opening {
                return;
            }
            fw.opening = true;
            fw.note = None;
        }
        let cache = self.fw.clone();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new().name("puni-fw-open".into()).spawn(move || {
            let res = if open { remote::open_firewall(port) } else { remote::close_firewall(port) };
            let next_state = remote::firewall_status(port);
            let mut fw = cache.lock().unwrap();
            fw.opening = false;
            if fw.port == port {
                fw.state = Some(next_state);
                fw.checked_at = Some(Instant::now());
            }
            fw.note = Some(match res {
                Ok(()) => (ok_msg, true),
                Err(e) => (e, false),
            });
            ctx.request_repaint();
        });
    }

    fn mark_copied(&mut self, ctx: &egui::Context, key: &'static str, text: String) {
        ctx.copy_text(text);
        self.copied_key = Some((key, Instant::now()));
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    fn is_copied(&mut self, key: &'static str) -> bool {
        match self.copied_key {
            Some((k, at)) if k == key && at.elapsed() < Duration::from_secs(2) => true,
            Some((_, at)) if at.elapsed() >= Duration::from_secs(2) => {
                self.copied_key = None;
                false
            }
            _ => false,
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        lang: &Lang,
        rt: &Runtime,
        state: &Arc<AppState>,
        settings: &mut Settings,
    ) {
        let tr = RemoteTr::get(lang);
        let p = *style::palette(ui);
        let status = remote::status();
        let devices = remote::devices();
        let active_port = if status.running && status.port > 0 { status.port } else { settings.port.max(1) };

        self.ensure_firewall_checked(ui.ctx(), active_port, false);

        // Keep status & pairing code countdown live while viewing this page.
        if settings.enabled || status.running {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        let lan_ips = if status.lan_ips.is_empty() { self.refresh_lan_ips() } else { status.lan_ips.clone() };

        self.status_section(ui, tr, &p, rt, state, settings, &status, active_port, &lan_ips);
        if settings.enabled {
            self.qr_section(ui, tr, &p, &status, active_port, &lan_ips);
        } else {
            self.pairing = None;
        }
        self.devices_section(ui, tr, &p, state, &devices);
        self.network_section(ui, tr, &p, rt, state, settings, &status);
    }

    #[allow(clippy::too_many_arguments)]
    fn status_section(
        &mut self,
        ui: &mut egui::Ui,
        tr: &RemoteTr,
        p: &style::Palette,
        rt: &Runtime,
        state: &Arc<AppState>,
        settings: &mut Settings,
        status: &Status,
        active_port: u16,
        lan_ips: &[String],
    ) {
        let toggle_busy = *self.toggle_busy.lock().unwrap();
        let toggle_err = self.toggle_err.lock().unwrap().clone();
        let (fw_state, fw_checking, fw_opening, fw_note) = {
            let fw = self.fw.lock().unwrap();
            (fw.state.clone(), fw.checking, fw.opening, fw.note.clone())
        };

        let mut do_refresh = false;
        let mut do_open_fw = false;
        let mut do_close_fw = false;
        let mut do_copy_addr: Option<String> = None;
        let was_enabled = settings.enabled;

        style::section(
            ui,
            tr.status_title,
            None,
            Some(tr.enable_help),
            |ui| {
                if style::icon_button(ui, Icon::REFRESH, tr.refresh).clicked() {
                    do_refresh = true;
                }
                let (fg, bg, label) = if let Some(_e) = status.error.as_ref().filter(|_| !status.running) {
                    (p.danger, p.danger_bg, tr.state_error)
                } else if status.running {
                    (p.ok, p.ok.gamma_multiply(0.14), tr.state_running)
                } else if was_enabled || toggle_busy {
                    (p.warn, p.warn.gamma_multiply(0.14), tr.state_starting)
                } else {
                    (p.muted_fg, p.secondary, tr.state_stopped)
                };
                style::badge(ui, label, fg, bg);
            },
            |ui| {
                let mut enabled = settings.enabled;
                let resp = ui.add_enabled_ui(!toggle_busy, |ui| style::toggle_row(ui, &mut enabled, tr.enable)).inner;
                if resp.changed() {
                    settings.enabled = enabled;
                    if !enabled {
                        self.pairing = None;
                    }
                    apply_enabled_live(rt, state, ui.ctx(), enabled, self.toggle_busy.clone(), self.toggle_err.clone());
                }

                if let Some(err) = status.error.as_ref().filter(|_| !status.running).or(toggle_err.as_ref()) {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        icons::show(ui, Icon::ALERT_CIRCLE, 15.0, p.danger);
                        ui.add(egui::Label::new(RichText::new(err).size(12.5).color(p.danger)).selectable(true).wrap());
                    });
                }

                style::row_rule(ui);

                // LAN IPv4 addresses
                let addr_str = lan_ips.iter().map(|ip| format!("{ip}:{active_port}")).collect::<Vec<_>>().join(", ");
                style::field_row(ui, tr.address_label, |ui| {
                    if let Some(first) = lan_ips.first() {
                        let first_addr = format!("{first}:{active_port}");
                        let copied = self.is_copied("addr");
                        let tip = if copied { tr.copied } else { tr.copy };
                        if style::icon_button(ui, if copied { Icon::CHECK } else { Icon::COPY }, tip).clicked() {
                            do_copy_addr = Some(first_addr);
                        }
                        ui.label(RichText::new(&addr_str).monospace().size(12.5).color(p.fg));
                    } else {
                        ui.label(RichText::new(tr.no_lan_ip).size(12.5).color(p.warn));
                    }
                });

                // Connected phones count
                let connected = status.connected_device_ids.len();
                style::field_row(ui, tr.connected_label, |ui| {
                    let (fg, bg) = if connected > 0 { (p.ok, p.ok.gamma_multiply(0.14)) } else { (p.muted_fg, p.secondary) };
                    style::badge(ui, &tr.connected_count.replace("{n}", &connected.to_string()), fg, bg);
                });

                // Windows Firewall status + 1-click Open button
                style::field_row(ui, tr.firewall_label, |ui| {
                    let wide = fw_state == Some(FirewallState::Wide);
                    let show_open = wide || matches!(fw_state, Some(FirewallState::Closed) | Some(FirewallState::Unknown(_)));
                    if show_open {
                        let label = if fw_opening {
                            tr.firewall_opening
                        } else if wide {
                            tr.firewall_narrow_btn
                        } else {
                            tr.firewall_open_btn
                        };
                        if ui.add_enabled_ui(!fw_opening && !fw_checking, |ui| style::secondary_button(ui, Some(Icon::SHIELD_CHECK), label)).inner.clicked() {
                            do_open_fw = true;
                        }
                    }
                    // Nothing has to stay open for a Remote that is off.
                    if !was_enabled && !status.running && (wide || fw_state == Some(FirewallState::Open)) {
                        if ui.add_enabled_ui(!fw_opening && !fw_checking, |ui| style::secondary_button(ui, None, tr.firewall_close_btn)).inner.clicked() {
                            do_close_fw = true;
                        }
                    }
                    if fw_checking {
                        ui.label(RichText::new(tr.firewall_checking).size(12.5).color(p.muted_fg));
                        style::spinner(ui, 13.0);
                    } else {
                        match &fw_state {
                            Some(FirewallState::Open) => {
                                let txt = tr.firewall_open.replace("{p}", &active_port.to_string());
                                style::badge(ui, &txt, p.ok, p.ok.gamma_multiply(0.14));
                            }
                            Some(FirewallState::Wide) => {
                                let txt = tr.firewall_wide.replace("{p}", &active_port.to_string());
                                style::badge(ui, &txt, p.warn, p.warn.gamma_multiply(0.14)).on_hover_text(tr.firewall_wide_help);
                            }
                            Some(FirewallState::Closed) => {
                                let txt = tr.firewall_closed.replace("{p}", &active_port.to_string());
                                style::badge(ui, &txt, p.warn, p.warn.gamma_multiply(0.14));
                            }
                            Some(FirewallState::Unknown(reason)) => {
                                style::badge(ui, tr.firewall_unknown, p.muted_fg, p.secondary).on_hover_text(reason.as_str());
                            }
                            None => {}
                        }
                    }
                });

                if let Some((msg, ok)) = fw_note {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let col = if ok { p.ok } else { p.danger };
                        icons::show(ui, if ok { Icon::CHECK_CIRCLE } else { Icon::ALERT_CIRCLE }, 15.0, col);
                        ui.add(egui::Label::new(RichText::new(msg).size(12.5).color(col)).selectable(true).wrap());
                    });
                }
            },
        );

        if let Some(addr) = do_copy_addr {
            self.mark_copied(ui.ctx(), "addr", addr);
        }
        if do_refresh {
            remote::refresh_addresses();
            self.lan_ips_cache.0 = None;
            self.ensure_firewall_checked(ui.ctx(), active_port, true);
            if status.running {
                self.pairing = remote::ensure_pairing_code();
            }
        }
        if do_open_fw {
            let ok_msg = tr.firewall_opened_ok.replace("{p}", &active_port.to_string());
            self.change_firewall(ui.ctx(), active_port, true, ok_msg);
        }
        if do_close_fw {
            let ok_msg = tr.firewall_closed_ok.replace("{p}", &active_port.to_string());
            self.change_firewall(ui.ctx(), active_port, false, ok_msg);
        }
    }

    fn qr_section(
        &mut self,
        ui: &mut egui::Ui,
        tr: &RemoteTr,
        p: &style::Palette,
        status: &Status,
        active_port: u16,
        lan_ips: &[String],
    ) {
        if status.running {
            self.pairing = remote::ensure_pairing_code();
        }
        let code_opt = self.pairing.clone();
        let mut regen = false;
        let mut copy_item: Option<(&'static str, String)> = None;

        style::section(ui, tr.qr_title, None, Some(tr.qr_help), |_| {}, |ui| {
            if !status.running {
                ui.horizontal(|ui| {
                    style::spinner(ui, 14.0);
                    ui.label(RichText::new(tr.qr_waiting).size(13.0).color(p.muted_fg));
                });
                return;
            }
            let Some(code) = code_opt else {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr.qr_unavailable).size(13.0).color(p.muted_fg));
                    if style::secondary_button(ui, Some(Icon::REFRESH), tr.new_code).clicked() {
                        regen = true;
                    }
                });
                return;
            };
            let rem = code.remaining_secs();
            let countdown = format_countdown(rem);
            let fp_fmt = format_fingerprint(&status.fingerprint);
            let endpoint = lan_ips.first().map(|ip| format!("{ip}:{active_port}")).unwrap_or_else(|| format!("127.0.0.1:{active_port}"));

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                draw_qr(ui, &code.uri, 210.0);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    ui.add_space(4.0);

                    // Pairing code pill
                    ui.label(RichText::new(tr.detail_code).size(12.0).color(p.muted_fg));
                    egui::Frame::new()
                        .fill(p.secondary)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(&code.code).monospace().size(20.0).color(p.fg).strong()).selectable(true));
                        });

                    // Expiration countdown
                    ui.horizontal(|ui| {
                        let col = if rem <= 30 { p.warn } else { p.muted_fg };
                        icons::show(ui, Icon::CLOCK, 14.0, col);
                        ui.label(RichText::new(tr.qr_expires_in.replace("{t}", &countdown)).size(12.5).color(col));
                    });

                    ui.add_space(2.0);
                    // Action buttons
                    ui.horizontal_wrapped(|ui| {
                        if style::primary_button(ui, Some(Icon::REFRESH), tr.new_code).clicked() {
                            regen = true;
                        }
                        let link_copied = self.is_copied("uri");
                        let btn_icon = if link_copied { Icon::CHECK } else { Icon::COPY };
                        let btn_label = if link_copied { tr.copied } else { tr.copy_link };
                        if style::secondary_button(ui, Some(btn_icon), btn_label).clicked() {
                            copy_item = Some(("uri", code.uri.clone()));
                        }
                    });
                });
            });

            ui.add_space(10.0);
            style::collapsing(RichText::new(tr.manual_details).size(13.0).color(p.fg))
                .id_salt("remote-manual-details")
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    egui::Grid::new("remote-manual-grid").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                        // IP:Port
                        ui.label(RichText::new(tr.detail_endpoint).size(12.5).color(p.muted_fg));
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(RichText::new(&endpoint).monospace().size(12.5).color(p.fg)).selectable(true));
                            let copied = self.is_copied("endpoint");
                            if style::icon_button(ui, if copied { Icon::CHECK } else { Icon::COPY }, if copied { tr.copied } else { tr.copy }).clicked() {
                                copy_item = Some(("endpoint", endpoint.clone()));
                            }
                        });
                        ui.end_row();

                        // Code
                        ui.label(RichText::new(tr.detail_code).size(12.5).color(p.muted_fg));
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(RichText::new(&code.code).monospace().size(12.5).color(p.fg)).selectable(true));
                            let copied = self.is_copied("code");
                            if style::icon_button(ui, if copied { Icon::CHECK } else { Icon::COPY }, if copied { tr.copied } else { tr.copy }).clicked() {
                                copy_item = Some(("code", code.code.clone()));
                            }
                        });
                        ui.end_row();

                        // SHA-256 Fingerprint
                        ui.label(RichText::new(tr.detail_fingerprint).size(12.5).color(p.muted_fg));
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(RichText::new(&fp_fmt).monospace().size(11.5).color(p.fg)).selectable(true));
                            let copied = self.is_copied("fp");
                            if style::icon_button(ui, if copied { Icon::CHECK } else { Icon::COPY }, if copied { tr.copied } else { tr.copy }).clicked() {
                                copy_item = Some(("fp", status.fingerprint.clone()));
                            }
                        });
                        ui.end_row();
                    });
                });
        });

        if regen {
            self.pairing = remote::regenerate_pairing_code();
            ui.ctx().request_repaint();
        }
        if let Some((k, val)) = copy_item {
            self.mark_copied(ui.ctx(), k, val);
        }
    }

    fn devices_section(
        &mut self,
        ui: &mut egui::Ui,
        tr: &RemoteTr,
        p: &style::Palette,
        state: &Arc<AppState>,
        devices: &[DeviceInfo],
    ) {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut revoke_id: Option<String> = None;

        style::section(ui, tr.devices_title, Some(devices.len()), Some(tr.devices_help), |_| {}, |ui| {
            if remote::devices_unsaved() {
                ui.label(RichText::new(tr.devices_unsaved).size(12.0).color(p.danger));
                ui.add_space(6.0);
                // Gone as soon as it is written.
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
            }
            if devices.is_empty() {
                style::empty_state(ui, Icon::LAPTOP, tr.no_devices);
                return;
            }
            for (idx, dev) in devices.iter().enumerate() {
                if idx > 0 {
                    style::row_rule(ui);
                }
                ui.horizontal(|ui| {
                    let dot_color = if dev.online { p.ok } else { p.muted_fg.gamma_multiply(0.55) };
                    style::dot(ui, dot_color);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal(|ui| {
                            ui.label(style::strong(&dev.name, 13.5).color(p.fg));
                            if !dev.model.trim().is_empty() {
                                ui.label(RichText::new(&dev.model).size(12.0).color(p.muted_fg));
                            }
                            if dev.online {
                                style::badge(ui, tr.online, p.ok, p.ok.gamma_multiply(0.14));
                            }
                        });
                        let mut parts = Vec::new();
                        if !dev.online {
                            parts.push(tr.offline.to_string());
                        }
                        if !dev.last_ip.trim().is_empty() {
                            parts.push(dev.last_ip.clone());
                        }
                        parts.push(tr.last_seen.replace("{t}", &relative_time(dev.last_seen_ms, now_ms, tr)));
                        let tip = tr.paired_at.replace("{t}", &relative_time(dev.paired_at_ms, now_ms, tr));
                        ui.label(RichText::new(parts.join(" · ")).size(12.0).color(p.muted_fg)).on_hover_text(tip);
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if style::row_action(ui, Icon::TRASH, tr.revoke, true).clicked() {
                            revoke_id = Some(dev.id.clone());
                        }
                    });
                });
            }
            if let Some((msg, ok)) = &self.device_note {
                ui.add_space(6.0);
                ui.label(RichText::new(msg).size(12.0).color(if *ok { p.ok } else { p.danger }));
            }
        });

        if let Some(id) = revoke_id {
            self.device_note = match remote::revoke_device(state, &id) {
                // (That it is not saved yet is said above the list.)
                remote::Revocation::Done | remote::Revocation::Unsaved => None,
                remote::Revocation::Unknown => Some((tr.revoke_failed.to_string(), false)),
            };
            ui.ctx().request_repaint();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn network_section(
        &mut self,
        ui: &mut egui::Ui,
        tr: &RemoteTr,
        p: &style::Palette,
        rt: &Runtime,
        state: &Arc<AppState>,
        settings: &mut Settings,
        status: &Status,
    ) {
        let cert_busy = *self.cert_busy.lock().unwrap();
        let cert_note = self.cert_note.lock().unwrap().clone();
        let port_ok = self.port_text.trim().parse::<u16>().ok().is_some_and(|v| v > 0);

        let mut do_regen_cert = false;

        style::section(ui, tr.network_title, None, Some(tr.network_help), |_| {}, |ui| {
            egui::Grid::new("remote-network-grid").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
                ui.label(tr.port_label);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.add(style::line_edit(&mut self.port_text).hint_text(DEFAULT_PORT.to_string()).desired_width(110.0));
                    if !port_ok {
                        ui.label(RichText::new(tr.port_invalid).size(12.0).color(p.danger));
                    }
                });
                ui.end_row();

                ui.label(tr.device_name_label);
                ui.add(style::line_edit(&mut settings.device_name).hint_text(tr.device_name_hint).desired_width(crate::style::fit(ui, 280.0)));
                ui.end_row();
            });

            ui.add_space(6.0);
            style::toggle_row(ui, &mut settings.discoverable, tr.discoverable_label);

            style::row_rule(ui);

            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(style::strong(tr.cert_label, 13.5).color(p.fg));
                    ui.add(egui::Label::new(RichText::new(tr.cert_help).size(12.0).color(p.muted_fg)).wrap());
                    if !status.fingerprint.trim().is_empty() {
                        let short: String = status.fingerprint.chars().filter(|c| c.is_ascii_hexdigit()).take(16).flat_map(|c| c.to_uppercase()).collect();
                        if !short.is_empty() {
                            ui.label(RichText::new(format!("SHA-256: {short}…")).monospace().size(11.5).color(p.muted_fg))
                                .on_hover_text(format_fingerprint(&status.fingerprint));
                        }
                    }
                });
            });
            ui.add_space(6.0);

            if !self.confirm_regen_cert {
                let label = if cert_busy { tr.regen_cert_busy } else { tr.regen_cert };
                if ui.add_enabled_ui(!cert_busy, |ui| style::secondary_button(ui, Some(Icon::SHIELD_CHECK), label)).inner.clicked() {
                    self.confirm_regen_cert = true;
                }
            } else {
                egui::Frame::new()
                    .fill(p.danger_bg)
                    .stroke(Stroke::new(1.0, p.danger.gamma_multiply(0.45)))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            icons::show(ui, Icon::ALERT, 16.0, p.danger);
                            ui.add(egui::Label::new(RichText::new(tr.regen_cert_warn).size(12.5).color(p.fg)).wrap());
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if style::danger_button(ui, Some(Icon::REFRESH), tr.regen_cert_confirm).clicked() {
                                do_regen_cert = true;
                                self.confirm_regen_cert = false;
                            }
                            if style::secondary_button(ui, None, tr.cancel).clicked() {
                                self.confirm_regen_cert = false;
                            }
                        });
                    });
            }

            if let Some((msg, ok)) = cert_note {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let col = if ok { p.ok } else { p.danger };
                    icons::show(ui, if ok { Icon::CHECK_CIRCLE } else { Icon::ALERT_CIRCLE }, 15.0, col);
                    ui.add(egui::Label::new(RichText::new(msg).size(12.5).color(col)).selectable(true).wrap());
                });
            }
        });

        if do_regen_cert {
            let mut busy = self.cert_busy.lock().unwrap();
            if !*busy {
                *busy = true;
                drop(busy);
                *self.cert_note.lock().unwrap() = None;
                let st = state.clone();
                let busy_arc = self.cert_busy.clone();
                let note_arc = self.cert_note.clone();
                let ctx = ui.ctx().clone();
                let ok_msg = tr.regen_cert_ok.to_string();
                rt.spawn(async move {
                    let res = remote::regenerate_cert(&st).await;
                    *note_arc.lock().unwrap() = Some(match res {
                        Ok(()) => (ok_msg, true),
                        Err(e) => (e, false),
                    });
                    *busy_arc.lock().unwrap() = false;
                    ctx.request_repaint();
                });
            }
        }
    }
}

/// Lightweight state for the chat header's quick Remote QR button & popover.
#[derive(Default)]
pub struct RemoteQuick {
    copied_at: Option<Instant>,
    toggle_busy: Arc<Mutex<bool>>,
    toggle_err: Arc<Mutex<Option<String>>>,
}

impl RemoteQuick {
    /// Draw the Remote icon button and its anchored quick QR popover.
    /// Returns `true` when the user clicked "Manage devices & settings…".
    pub fn show_header_button(
        &mut self,
        ui: &mut egui::Ui,
        lang: &Lang,
        rt: &Runtime,
        state: &Arc<AppState>,
    ) -> bool {
        let tr = RemoteTr::get(lang);
        let p = *style::palette(ui);
        // Drawn in every frame of the chat: only what costs nothing to ask. The
        // addresses of this PC are read for the open popover.
        let badge = remote::badge();
        let connected = badge.connected;
        let popup_id = egui::Id::unique("remote-quick-popover");
        let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);

        let tip = if connected > 0 {
            tr.quick_tip_connected.replace("{n}", &connected.to_string())
        } else if badge.running {
            tr.quick_tip_on.to_string()
        } else {
            tr.quick_tip_off.to_string()
        };

        let resp = style::icon_button_sized(ui, Icon::PAIRING, &tip, 28.0, popup_open);
        // Tiny status dot at the top-right corner of the icon button.
        if connected > 0 {
            ui.painter().circle_filled(resp.rect.right_top() + egui::vec2(-5.5, 5.5), 3.0, p.ok);
        } else if badge.running {
            ui.painter().circle_filled(resp.rect.right_top() + egui::vec2(-5.5, 5.5), 3.0, p.accent);
        }
        if resp.clicked() && !popup_open {
            // The code to scan must have the address of the network the PC is in now.
            remote::refresh_addresses();
        }

        let mut open_settings = false;
        let toggle_busy = *self.toggle_busy.lock().unwrap();
        let toggle_err = self.toggle_err.lock().unwrap().clone();
        let just_copied = self.copied_at.is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        if self.copied_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(2)) {
            self.copied_at = None;
        }

        egui::Popup::from_toggle_button_response(&resp)
            .id(popup_id)
            .align(egui::RectAlign::BOTTOM_END)
            .gap(6.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                let status = remote::status();
                ui.set_min_width(248.0);
                ui.set_max_width(280.0);
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    icons::show(ui, Icon::PAIRING, 15.0, p.accent);
                    ui.label(style::strong(tr.quick_title, 14.0).color(p.fg));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (fg, bg, label) = if let Some(_e) = status.error.as_ref().filter(|_| !status.running) {
                            (p.danger, p.danger_bg, tr.state_error)
                        } else if status.running {
                            (p.ok, p.ok.gamma_multiply(0.14), tr.state_running)
                        } else if toggle_busy {
                            (p.warn, p.warn.gamma_multiply(0.14), tr.state_starting)
                        } else {
                            (p.muted_fg, p.secondary, tr.state_stopped)
                        };
                        style::badge(ui, label, fg, bg);
                    });
                });
                ui.add_space(6.0);

                if !status.running {
                    if let Some(err) = status.error.as_ref().or(toggle_err.as_ref()) {
                        ui.add(egui::Label::new(RichText::new(err).size(12.0).color(p.danger)).wrap());
                        ui.add_space(6.0);
                    } else if !toggle_busy {
                        ui.add(egui::Label::new(RichText::new(tr.quick_disabled_help).size(12.5).color(p.muted_fg)).wrap());
                        ui.add_space(8.0);
                    } else {
                        ui.horizontal(|ui| {
                            style::spinner(ui, 13.0);
                            ui.label(RichText::new(tr.qr_waiting).size(12.5).color(p.muted_fg));
                        });
                        ui.add_space(8.0);
                        ui.ctx().request_repaint_after(Duration::from_millis(500));
                    }
                    ui.horizontal(|ui| {
                        let btn_label = if toggle_busy { tr.state_starting } else { tr.quick_enable_btn };
                        if ui.add_enabled_ui(!toggle_busy, |ui| style::primary_button(ui, Some(Icon::PAIRING), btn_label)).inner.clicked() {
                            apply_enabled_live(rt, state, ui.ctx(), true, self.toggle_busy.clone(), self.toggle_err.clone());
                        }
                        if style::secondary_button(ui, None, tr.quick_open_settings).clicked() {
                            open_settings = true;
                            ui.close();
                        }
                    });
                } else {
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                    let summary_ip = status.lan_ips.first().map(|ip| format!("{ip}:{}", status.port)).unwrap_or_else(|| format!("port {}", status.port));
                    let summary = format!("{summary_ip} · {}", tr.connected_count.replace("{n}", &connected.to_string()));
                    ui.label(RichText::new(summary).size(12.0).color(p.muted_fg));
                    ui.add_space(8.0);

                    if let Some(code) = remote::ensure_pairing_code() {
                        ui.vertical_centered(|ui| {
                            draw_qr(ui, &code.uri, 176.0);
                            ui.add_space(6.0);
                            ui.add(egui::Label::new(RichText::new(&code.code).monospace().size(15.0).color(p.fg).strong()).selectable(true));
                            let rem = code.remaining_secs();
                            let col = if rem <= 30 { p.warn } else { p.muted_fg };
                            ui.label(RichText::new(tr.qr_expires_in.replace("{t}", &format_countdown(rem))).size(11.5).color(col));
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if style::secondary_button(ui, Some(Icon::REFRESH), tr.new_code).clicked() {
                                let _ = remote::regenerate_pairing_code();
                                ui.ctx().request_repaint();
                            }
                            let tip = if just_copied { tr.copied } else { tr.copy_link };
                            if style::icon_button_sized(ui, if just_copied { Icon::CHECK } else { Icon::COPY }, tip, 32.0, false).clicked() {
                                ui.ctx().copy_text(code.uri.clone());
                                self.copied_at = Some(Instant::now());
                                ui.ctx().request_repaint_after(Duration::from_secs(2));
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(tr.qr_unavailable).size(12.0).color(p.muted_fg));
                            if style::secondary_button(ui, Some(Icon::REFRESH), tr.new_code).clicked() {
                                let _ = remote::regenerate_pairing_code();
                            }
                        });
                    }

                    style::menu_separator(ui);
                    if style::menu_action(ui, Icon::SETTINGS, tr.quick_manage, false).clicked() {
                        open_settings = true;
                        ui.close();
                    }
                }
            });

        open_settings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_helpers_produce_clean_output() {
        assert_eq!(
            format_fingerprint("ab:cd:ef:01:23:45:67:89"),
            "ABCD EF01 2345 6789"
        );
        assert_eq!(format_countdown(0), "00:00");
        assert_eq!(format_countdown(65), "01:05");
        let en = RemoteTr::get(&Lang::En);
        let now = 200_000_000_i64;
        assert_eq!(relative_time(0, now, en), "—");
        assert_eq!(relative_time(now - 10_000, now, en), en.time_just_now);
        assert_eq!(relative_time(now - 120_000, now, en), "2m ago");
        assert_eq!(relative_time(now - 7_200_000, now, en), "2h ago");
        assert_eq!(relative_time(now - 172_800_000, now, en), "2d ago");
    }

    #[test]
    fn remote_tr_prefix_and_keys_are_populated() {
        assert_eq!(RemoteTr::PREFIX, "remote");
        assert!(!RemoteTr::KEYS.is_empty());
        assert!(!RemoteTr::VI.nav.is_empty());
        assert!(!RemoteTr::EN.nav.is_empty());
    }
}
