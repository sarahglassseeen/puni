//! System tray icon and its menu.

use std::sync::mpsc;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::i18n::Tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    NewChat,
    ToggleMascot,
    ToggleAutostart,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    pub autostart_item: CheckMenuItem,
    pub mascot_item: CheckMenuItem,
}

impl Tray {
    /// Shows `text` as the tray tooltip (`None` restores the app name).
    pub fn set_status(&self, text: Option<&str>) {
        let tip = match text {
            Some(t) => format!("PUNI — {t}"),
            None => "PUNI".to_string(),
        };
        let _ = self.icon.set_tooltip(Some(tip));
    }
}

/// Builds the tray icon. Clicks are sent to `tx` and `wake` is called so the UI
/// handles them even while the window is hidden.
pub fn build(
    t: &Tr,
    icon_rgba: (Vec<u8>, u32, u32),
    autostart_on: bool,
    mascot_on: bool,
    tx: mpsc::Sender<TrayAction>,
    wake: impl Fn() + Send + Sync + Clone + 'static,
) -> Result<Tray, String> {
    let open = MenuItem::new(t.tray_open, true, None);
    let new_chat = MenuItem::new(t.tray_new_chat, true, None);
    let mascot_item = CheckMenuItem::new(t.tray_mascot, true, mascot_on, None);
    let autostart_item = CheckMenuItem::new(t.tray_autostart, true, autostart_on, None);
    let quit = MenuItem::new(t.tray_quit, true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &open,
        &new_chat,
        &PredefinedMenuItem::separator(),
        &mascot_item,
        &PredefinedMenuItem::separator(),
        &autostart_item,
        &PredefinedMenuItem::separator(),
        &quit,
    ])
    .map_err(|e| e.to_string())?;

    let ids = [
        (open.id().clone(), TrayAction::Show),
        (new_chat.id().clone(), TrayAction::NewChat),
        (mascot_item.id().clone(), TrayAction::ToggleMascot),
        (autostart_item.id().clone(), TrayAction::ToggleAutostart),
        (quit.id().clone(), TrayAction::Quit),
    ];
    let menu_tx = tx.clone();
    let menu_wake = wake.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        if let Some((_, action)) = ids.iter().find(|(id, _)| *id == e.id) {
            let _ = menu_tx.send(*action);
            menu_wake();
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = e {
            let _ = tx.send(TrayAction::Show);
            wake();
        }
    }));

    let (rgba, w, h) = icon_rgba;
    let icon = tray_icon::Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string())?;
    let tray = TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip("PUNI")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(Tray { icon: tray, autostart_item, mascot_item })
}
