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
    pub items: Items,
}

/// What the menu holds.
pub struct Items {
    open: MenuItem,
    new_chat: MenuItem,
    pub mascot: CheckMenuItem,
    pub autostart: CheckMenuItem,
    quit: MenuItem,
}

impl Items {
    fn new(t: &Tr, autostart_on: bool, mascot_on: bool) -> Self {
        Self {
            open: MenuItem::new(t.tray_open, true, None),
            new_chat: MenuItem::new(t.tray_new_chat, true, None),
            mascot: CheckMenuItem::new(t.tray_mascot, true, mascot_on, None),
            autostart: CheckMenuItem::new(t.tray_autostart, true, autostart_on, None),
            quit: MenuItem::new(t.tray_quit, true, None),
        }
    }

    /// The menu lives as long as PUNI, and the language may change meanwhile.
    pub fn set_language(&self, t: &Tr) {
        self.open.set_text(t.tray_open);
        self.new_chat.set_text(t.tray_new_chat);
        self.mascot.set_text(t.tray_mascot);
        self.autostart.set_text(t.tray_autostart);
        self.quit.set_text(t.tray_quit);
    }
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
    let items = Items::new(t, autostart_on, mascot_on);
    let menu = Menu::new();
    menu.append_items(&[
        &items.open,
        &items.new_chat,
        &PredefinedMenuItem::separator(),
        &items.mascot,
        &PredefinedMenuItem::separator(),
        &items.autostart,
        &PredefinedMenuItem::separator(),
        &items.quit,
    ])
    .map_err(|e| e.to_string())?;

    let ids = [
        (items.open.id().clone(), TrayAction::Show),
        (items.new_chat.id().clone(), TrayAction::NewChat),
        (items.mascot.id().clone(), TrayAction::ToggleMascot),
        (items.autostart.id().clone(), TrayAction::ToggleAutostart),
        (items.quit.id().clone(), TrayAction::Quit),
    ];
    let menu_tx = tx.clone();
    let menu_wake = wake.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        if let Some((_, action)) = ids.iter().find(|(id, _)| *id == e.id) {
            let _ = menu_tx.send(*action);
            menu_wake();
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| match e {
        TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => {
            let _ = tx.send(TrayAction::Show);
            wake();
        }
        // The menu may be opened next: the app looks after its marks first.
        TrayIconEvent::Enter { .. } => wake(),
        _ => {}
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
    Ok(Tray { icon: tray, items })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PUNI stays in the tray for days: its menu speaks the language of the window.
    #[test]
    fn the_menu_follows_the_language() {
        let items = Items::new(&Tr::VI, true, false);
        let says = || [items.open.text(), items.new_chat.text(), items.mascot.text(), items.autostart.text(), items.quit.text()];
        let of = |t: &Tr| [t.tray_open, t.tray_new_chat, t.tray_mascot, t.tray_autostart, t.tray_quit].map(String::from);
        assert!(says() == of(&Tr::VI) && of(&Tr::VI) != of(&Tr::EN));
        items.mascot.set_checked(true);
        items.set_language(&Tr::EN);
        assert_eq!(says(), of(&Tr::EN));
        assert!(items.autostart.is_checked() && items.mascot.is_checked(), "the marks stay");
        items.set_language(&Tr::VI);
        assert_eq!(says(), of(&Tr::VI));
    }
}
