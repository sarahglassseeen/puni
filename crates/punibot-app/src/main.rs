#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio_file;
mod automations_page;
mod channels_page;
mod clean;
mod coding_page;
mod context_view;
mod diffs;
mod docks;
mod crew_page;
mod fonts;
mod i18n;
mod icons;
mod mascot;
mod mascot_host;
mod mcp_page;
mod md_links;
mod md_tail;
mod model_menu;
mod notify;
mod platform;
mod prefs;
mod remote_page;
mod rules_page;
mod scroll_ux;
mod settings;
mod skills_page;
mod speech;
mod steps;
mod style;
mod talk;
mod thread;
mod tray;
mod usage_page;
mod voice;
mod voice_page;
mod wake;
mod wake_sr;
mod wake_voice;

use eframe::egui;
use std::sync::Arc;

const ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

pub fn icon_rgba() -> (Vec<u8>, u32, u32) {
    match image::load_from_memory(ICON_PNG) {
        Ok(img) => {
            let img = img.into_rgba8();
            let (w, h) = img.dimensions();
            (img.into_raw(), w, h)
        }
        Err(_) => (vec![0; 4], 1, 1),
    }
}

/// `punibot.exe trigger <id> [message]`: queues a message for a local trigger
/// (created in a chat with `/trigger <name>`). The message is read from stdin
/// when it is not given. The running app picks it up within a few seconds.
fn run_trigger_cli(args: &[String]) -> i32 {
    platform::attach_parent_console();
    let Some(id) = args.first() else {
        eprintln!("usage: PUNI trigger <id> [message]   (message from stdin when omitted)");
        return 2;
    };
    let message = match args.get(1..).filter(|rest| !rest.is_empty()) {
        Some(rest) => rest.join(" "),
        None => {
            let mut s = String::new();
            let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s);
            s
        }
    };
    let cfg = punibot_core::config::peek_config();
    let ws = std::path::PathBuf::from(&cfg.agents.defaults.workspace);
    match punibot_core::automation::enqueue_trigger(&ws, id, &message) {
        Ok(()) => {
            println!("Queued for trigger {id}.");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("trigger") {
        std::process::exit(run_trigger_cli(&args[2..]));
    }
    // The island (Daozai) runs as a child process of this same exe: `PUNI.exe island --punibot <port>`.
    if args.get(1).map(String::as_str) == Some("island") {
        let code = daozai::shell::main();
        std::process::exit(if code == std::process::ExitCode::SUCCESS { 0 } else { 1 });
    }
    // The Desktop Pet runs in an isolated DX12 DirectComposition overlay: `PUNI.exe mascot`.
    if args.get(1).map(String::as_str) == Some("mascot") {
        std::process::exit(punibot_pet::run_mascot_overlay());
    }
    let start_hidden = args.iter().any(|a| a == "--minimized");

    let data_dir = punibot_core::config::data_dir();
    let (mutex_name, event_name) = platform::instance_names(&data_dir);
    let guard = match platform::acquire(&mutex_name, &event_name) {
        platform::Acquire::First(g) => g,
        platform::Acquire::OutOfReach => {
            platform::fatal("PUNI đang chạy bằng quyền quản trị. Mở nó từ biểu tượng ở khay hệ thống (góc phải thanh tác vụ), hoặc thoát nó ở đó rồi mở lại.

PUNI is running as administrator. Open it from its icon in the system tray, or quit it there and start it again.");
            return;
        }
        platform::Acquire::AlreadyRunning => 'held: {
            // (15 seconds after "Quit" PUNI is gone at the latest, see `runtime::must_end`.)
            if let Some(guard) = platform::once_it_has_gone(&mutex_name, &event_name, std::time::Duration::from_secs(15), platform::window_is_up) {
                break 'held guard;
            }
            // A different build (e.g. an older punibot.exe still starting with
            // Windows) holds the data folder: offer to replace it with this one.
            // Only the copy that holds this data folder counts (other copies
            // may run with other data folders): find it by waking it.
            let others = platform::other_builds();
            let Some(holder) = platform::holder_pid(&event_name, &others) else {
                // The same build (its window is now in front), or unknown: leave it be.
                return;
            };
            let Some(path) = others.iter().find(|(p, _)| *p == holder).map(|(_, path)| path.clone()) else { return };
            if !platform::ask_replace(&path) {
                return;
            }
            // That copy and its own child processes (same file).
            for (pid, _) in others.iter().filter(|(_, p)| *p == path) {
                platform::end_process(*pid);
            }
            let mut acquired = None;
            for _ in 0..50 {
                if let platform::Acquire::First(g) = platform::acquire(&mutex_name, &event_name) {
                    acquired = Some(g);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            match acquired {
                Some(g) => g,
                None => {
                    platform::fatal("Không đóng được bản PUNI/punibot đang chạy. Hãy thoát nó từ khay hệ thống rồi mở lại.

Could not close the running copy. Quit it from the tray, then start PUNI again.");
                    return;
                }
            }
        }
    };

    // Chat channel drivers must be known before the runtime starts them.
    punibot_channels::register_all();
    let runtime = match punibot_core::runtime::Runtime::start() {
        Ok(r) => r,
        Err(e) => {
            platform::fatal(&format!("PUNI could not start:\n\n{e}"));
            return;
        }
    };

    // The window lets go of `guard` before the last is put right (`finish`).
    let until_the_end = guard.twin();
    let (rgba, width, height) = icon_rgba();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PUNI")
            .with_app_id("punibot")
            .with_inner_size([1180.0, 800.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(Arc::new(egui::IconData { rgba, width, height })),
        ..Default::default()
    };

    let result = eframe::run_native(
        "PUNI",
        options,
        Box::new(move |cc| Ok(Box::new(app::PunibotApp::new(cc, runtime, guard, start_hidden)))),
    );
    punibot_core::runtime::finish();
    drop(until_the_end);
    if let Err(e) = result {
        platform::fatal(&format!("PUNI could not open its window:\n\n{e}"));
    }
}

